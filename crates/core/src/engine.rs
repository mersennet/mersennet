use crate::bridge::{BridgeDomain, BridgeMessage, BridgeQueue};
use crate::code_publication::{CodePublicationRegistry, PublishedCodeAttestation};
use crate::commit_reveal::{CommitRevealError, CommitRevealPool, TxCommitment, TxReveal};
use crate::consensus::{
    Consensus, EvidenceKind, Finalization, Reward, RoundResult, Slashing, SlashingEvidence,
    Unbonding, Validator, ValidatorChange,
};
use crate::crypto::{self, SignedTransaction};

/// On import, a block's proposer is accepted if it is the elected leader for
/// this height at any round in `0..MAX_LEADER_ROUND_WINDOW`. The leader rotates
/// each round on timeout, so this bounds how far a legitimately-elected leader
/// can be from round 0 while still rejecting non-leaders.
const MAX_LEADER_ROUND_WINDOW: u64 = 32;

/// See `EngineConfig::resume_root_check`; set before the engine is built.
static RESUME_ROOT_CHECK_FATAL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_resume_root_check_fatal(fatal: bool) {
    RESUME_ROOT_CHECK_FATAL.store(fatal, std::sync::atomic::Ordering::Relaxed);
}
use crate::errors::MersennetOrdersError;
use crate::events::{
    BridgeEvent, BridgeQueueKind, DomainEvent, DomainEventRecord, MersennetOrdersEvent,
};
use crate::fba::{AuctionResult, BatchOrder, FBAEngine};
use crate::hotstuff2::{HotStuff2, HotStuff2Result};
use crate::mempool::{Mempool, TxRejection};
use crate::mersennet_orders::{
    MarketId, MersennetOrdersState, Order, OrderBookView, OrderId, OrderOutcome, Side, TimeInForce,
};
use crate::network::NetworkSim;
use crate::parallel::ParallelExecutor;
use crate::precompiles;
use crate::state::PersistentState;
use crate::state::SnapshotMeta;
use crate::state_redb::RedbState;
use crate::state_trait::StateBackend;
use anyhow::Result;
use revm::db::InMemoryDB;
use revm::primitives::{
    AccountInfo, Address, B256, Bytecode, Bytes, Env, ExecutionResult, KECCAK_EMPTY, SpecId,
    TxKind, U256, keccak256,
};
use revm::{Database, Evm};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Best-effort conversion of a `U256` to `f64` for Prometheus
/// gauges. Saturates at `u128::MAX` worth of precision; that's
/// fine for monitoring (no integer correctness depends on it).
#[inline]
fn f64_from_u256(v: U256) -> f64 {
    let lo: u128 = v.try_into().unwrap_or(u128::MAX);
    lo as f64
}

use crate::account_abstraction::Bundler;
use crate::encrypted_mempool::EncryptedMempool;
use crate::flat_state::{FlatAccount, FlatState, StateChangeset};
use crate::formal_verification::InvariantChecker;
use crate::intents::IntentEngine;
use crate::liquidation_auction::LiquidationAuction;
use crate::mainnet::MainnetGuard;
use crate::market_maker::MarketMakerEngine;
use crate::shielded_evm::{ShieldedEnvelope, ShieldedEvm};
use crate::shielded_orders::{ShieldedOrdersEngine, decode_threshold_order_intent};
use crate::shielded_persistence::ShieldedPersistence;
use crate::threshold_mempool::ThresholdMempool;
use mersennet_zkp::sp1::{CanonicalShieldedEvent, U256Bytes, build_shielded_tick_events};

/// Synthetic execution result returned by `apply_shielded_tx` when
/// the shielded path is unavailable (e.g. pre-fork, missing payload).
fn shielded_failed_execution(reason: &str) -> TxExecution {
    let topic = B256::from(keccak256(b"ShieldedTxRejected(string)"));
    TxExecution {
        success: false,
        gas_used: 0,
        output: Bytes::new(),
        created_address: None,
        logs: vec![LogEntry {
            address: Address::ZERO,
            topics: vec![topic],
            data: Bytes::from(reason.as_bytes().to_vec()),
        }],
    }
}

pub mod abi {
    use super::*;

    #[allow(dead_code)]
    pub fn selector(signature: &str) -> [u8; 4] {
        let hash = keccak256(signature.as_bytes());
        [hash[0], hash[1], hash[2], hash[3]]
    }

    #[allow(dead_code)]
    pub fn decode_u64(output: &Bytes) -> Option<u64> {
        if output.len() < 32 {
            return None;
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&output[24..32]);
        Some(u64::from_be_bytes(bytes))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Transaction {
    pub from: Address,
    pub to: Option<Address>,
    pub value: U256,
    pub data: Bytes,
    pub gas_limit: u64,
    pub gas_price: U256,
    pub nonce: u64,
    pub chain_id: Option<u64>,
    /// ECDSA signature (r, s, v). None means unsigned (legacy/backward-compat).
    pub signature: Option<(U256, U256, u64)>,
    /// EIP-2718 typed-transaction type byte. `0x00` = legacy /
    /// pre-2718, `0x02` = EIP-1559, `0x7E` = shielded
    /// (privacy-redesign Phase 4). Default zero for backward compat.
    #[serde(default)]
    pub tx_type: u8,
    /// Body of a `0x7E` shielded transaction. `None` for legacy /
    /// EIP-1559 txs. The discriminated union of variants lives in
    /// [`crate::shielded_evm::ShieldedEnvelope`].
    #[serde(default)]
    pub shielded_payload: Option<crate::shielded_evm::ShieldedEnvelope>,
    /// Canonical transaction hash. For txs decoded from standard
    /// Ethereum RLP (`eth_sendRawTransaction`) this is
    /// `keccak256(raw_rlp)` — exactly what MetaMask/ethers compute — so
    /// the wallet can track the tx and `eth_getTransactionByHash` finds
    /// it. `None` for internally-built txs, which fall back to the
    /// field-derived hash.
    #[serde(default)]
    pub hash: Option<B256>,
    /// The signed envelope a wallet transaction arrived in. Its signature is
    /// over fields this struct does not keep (EIP-1559 fees, access list), so
    /// an importer can only verify the sender from these bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Bytes>,
}

impl Transaction {
    /// The hash a wallet or explorer uses to look this transaction up: the
    /// keccak of the raw RLP envelope when the tx arrived through
    /// `eth_sendRawTransaction`, otherwise a deterministic digest of the
    /// fields (internally built txs). The RPC serves `eth_getTransactionByHash`
    /// / `eth_getTransactionReceipt` by this value and the state backends
    /// index blocks by it.
    pub fn canonical_hash(&self) -> B256 {
        if let Some(h) = self.hash {
            return h;
        }
        let mut payload = Vec::new();
        payload.extend_from_slice(self.from.as_slice());
        payload.push(if self.to.is_some() { 1 } else { 0 });
        if let Some(to) = self.to {
            payload.extend_from_slice(to.as_slice());
        }
        payload.extend_from_slice(&self.value.to_be_bytes::<32>());
        payload.extend_from_slice(&self.gas_price.to_be_bytes::<32>());
        payload.extend_from_slice(&self.gas_limit.to_be_bytes());
        payload.extend_from_slice(&self.nonce.to_be_bytes());
        payload.extend_from_slice(self.data.as_ref());
        payload.extend_from_slice(&self.chain_id.unwrap_or_default().to_be_bytes());
        revm::primitives::keccak256(payload)
    }
}

impl Default for Transaction {
    fn default() -> Self {
        Self {
            from: Address::ZERO,
            to: None,
            value: U256::ZERO,
            data: Bytes::new(),
            gas_limit: 0,
            gas_price: U256::ZERO,
            nonce: 0,
            chain_id: None,
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxExecution {
    pub success: bool,
    pub gas_used: u64,
    pub output: Bytes,
    pub created_address: Option<Address>,
    pub logs: Vec<LogEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEntry {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub success: bool,
    pub gas_used: u64,
    pub output: Bytes,
    pub created_address: Option<Address>,
    pub error: Option<String>,
    pub logs: Vec<LogEntry>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Block {
    pub number: u64,
    pub chain_id: u64,
    pub timestamp: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub base_fee: U256,
    pub coinbase: Address,
    pub hash: B256,
    /// Hash of the parent block (`B256::ZERO` at genesis). Makes the
    /// chain a real hash-linked structure; validated on import.
    #[serde(default)]
    pub parent_hash: B256,
    pub proposer: Address,
    pub finalized: bool,
    pub consensus: Finalization,
    pub unbonded: Vec<Unbonding>,
    pub applied_validator_changes: Vec<ValidatorChange>,
    pub slashes: Vec<Slashing>,
    pub finality_rounds: Vec<RoundResult>,
    pub slashing_evidence: Vec<SlashingEvidence>,
    pub rewards: Vec<Reward>,
    pub total_reward: U256,
    pub burned_reward: U256,
    pub state_root: B256,
    pub transactions: Vec<Transaction>,
    pub receipts: Vec<Receipt>,
    pub bridge_orders_to_evm: Vec<BridgeMessage>,
    pub bridge_evm_to_orders: Vec<BridgeMessage>,
    pub domain_events: Vec<DomainEvent>,
    /// Root of the shielded note commitment tree at end-of-block.
    /// `B256::ZERO` for pre-privacy-fork blocks. Privacy-redesign
    /// Phase 4.
    #[serde(default)]
    pub shielded_state_root: B256,
    /// Root of the nullifier set at end-of-block.
    /// `B256::ZERO` for pre-fork blocks.
    #[serde(default)]
    pub nullifier_root: B256,
    /// Root of public market-aggregate state (clearing prices,
    /// bucketed depth, auction stats). `B256::ZERO` pre-fork.
    #[serde(default)]
    pub shielded_event_root: B256,
    /// SP1 state-transition proof for this block.
    /// `None` until Workstream E delivers the real prover.
    #[serde(default)]
    pub state_proof: Option<crate::zk_proofs::StateTransitionProof>,
    /// Proposer's signature over `(height, hash)` as `(r, s, y_parity)`.
    /// Proves the block was authored by `proposer`; verified on import so a
    /// non-validator cannot inject blocks. `None` only for locally produced
    /// blocks before signing and for genesis.
    #[serde(default)]
    pub proposer_sig: Option<(U256, U256, u64)>,
    /// The receipts root this block's hash commits to, kept only when it is
    /// not the root of `receipts`. An importer stores the receipts it rebuilds
    /// by re-executing the block (the wire form drops logs), and a producer on
    /// an older build after a switch hashed receipts this node does not
    /// rebuild: without this root the stored block, and every copy served
    /// from it, would no longer re-derive its own hash. `None` whenever
    /// `receipts` re-derive the hash (every block an up-to-date producer
    /// makes) and for blocks stored before this field existed. Omitted from
    /// the JSON when `None`, so those blocks are stored byte for byte as
    /// before, and older binaries ignore the field when it is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_receipts_root: Option<B256>,
}

impl Default for Block {
    fn default() -> Self {
        Self {
            number: 0,
            chain_id: 0,
            timestamp: 0,
            gas_limit: 0,
            gas_used: 0,
            base_fee: U256::ZERO,
            coinbase: Address::ZERO,
            hash: B256::ZERO,
            parent_hash: B256::ZERO,
            proposer: Address::ZERO,
            finalized: false,
            consensus: Finalization::default(),
            unbonded: Vec::new(),
            applied_validator_changes: Vec::new(),
            slashes: Vec::new(),
            finality_rounds: Vec::new(),
            slashing_evidence: Vec::new(),
            rewards: Vec::new(),
            total_reward: U256::ZERO,
            burned_reward: U256::ZERO,
            state_root: B256::ZERO,
            transactions: Vec::new(),
            receipts: Vec::new(),
            bridge_orders_to_evm: Vec::new(),
            bridge_evm_to_orders: Vec::new(),
            domain_events: Vec::new(),
            shielded_state_root: B256::ZERO,
            nullifier_root: B256::ZERO,
            shielded_event_root: B256::ZERO,
            state_proof: None,
            proposer_sig: None,
            producer_receipts_root: None,
        }
    }
}

#[derive(Debug)]
pub struct EvmEngine {
    pub state: Box<dyn StateBackend>,
    pub db: InMemoryDB,
}

#[derive(Debug)]
pub struct ConsensusEngine {
    pub inner: Consensus,
    pub network: NetworkSim,
    pub hotstuff2: Option<HotStuff2>,
}

#[derive(Debug)]
pub struct OrdersEngine {
    pub state: MersennetOrdersState,
}

#[derive(Debug)]
pub struct BridgeEngine {
    pub orders_to_evm: BridgeQueue,
    pub evm_to_orders: BridgeQueue,
}

impl ConsensusEngine {
    pub fn validators(&self) -> &[Validator] {
        self.inner.validators()
    }

    pub fn total_stake(&self) -> U256 {
        self.inner.total_stake()
    }

    pub fn set_unbonding_period(&mut self, period: u64) {
        self.inner.set_unbonding_period(period);
    }

    pub fn set_round_timeout_ms(&mut self, timeout_ms: u64) {
        self.inner.set_round_timeout_ms(timeout_ms);
    }

    pub fn replace_validators(&mut self, validators: Vec<Validator>) {
        self.inner.replace_validators(validators);
    }

    pub fn set_slashing_bps(&mut self, double_sign_bps: u64, timeout_bps: u64) {
        self.inner.set_slashing_bps(double_sign_bps, timeout_bps);
    }

    pub fn set_slashing_escalation(&mut self, step_bps: u64, max_bps: u64) {
        self.inner.set_slashing_escalation(step_bps, max_bps);
    }

    pub fn set_miss_precommit(&mut self, validator: Address) {
        self.inner.set_miss_precommit(validator);
    }

    pub fn set_miss_prevote(&mut self, validator: Address) {
        self.inner.set_miss_prevote(validator);
    }

    pub fn set_token_economics(
        &mut self,
        max_supply: U256,
        initial_reward_per_block: U256,
        halving_interval: u64,
    ) {
        self.inner
            .set_token_economics(max_supply, initial_reward_per_block, halving_interval);
    }

    pub fn stake(&mut self, address: Address, stake: U256) -> Result<()> {
        self.inner.stake(address, stake)
    }

    pub fn queue_stake(&mut self, address: Address, amount: U256) {
        self.inner.queue_stake(address, amount);
    }

    pub fn queue_unbond(&mut self, address: Address, amount: U256) {
        self.inner.queue_unbond(address, amount);
    }

    pub fn queue_slash(&mut self, address: Address, amount: U256, reason: impl Into<String>) {
        self.inner.queue_slash(address, amount, reason);
    }

    pub fn apply_pending_changes(&mut self, height: u64) -> Vec<ValidatorChange> {
        self.inner.apply_pending_changes(height)
    }

    pub fn run_finality_rounds(
        &mut self,
        block_hash: B256,
        height: u64,
        rounds: u64,
    ) -> (Vec<RoundResult>, Vec<SlashingEvidence>) {
        self.inner
            .run_finality_rounds(block_hash, height, rounds, &mut self.network)
    }

    pub fn slash_amount_for_evidence(
        &self,
        evidence: &SlashingEvidence,
        current_height: u64,
    ) -> U256 {
        self.inner
            .slash_amount_for_evidence(evidence, current_height)
    }

    pub fn record_offense(&mut self, validator: Address) {
        self.inner.record_offense(validator);
    }

    pub fn finalize(&mut self, block_hash: B256, height: u64) -> Finalization {
        self.inner.finalize(block_hash, height)
    }

    pub fn process_unbonding(&mut self, height: u64) -> Vec<Unbonding> {
        self.inner.process_unbonding(height)
    }

    pub fn apply_pending_slashes(&mut self, height: u64) -> Vec<Slashing> {
        self.inner.apply_pending_slashes(height)
    }

    pub fn pending_slash_count(&self) -> usize {
        self.inner.pending_slash_count()
    }

    /// Run a single HotStuff-2 round. Lazily initialises the HotStuff-2 state
    /// machine from the current validator set on first call.
    pub fn run_hotstuff2_round(&mut self, block_hash: B256, height: u64) -> HotStuff2Result {
        let hs = self.hotstuff2.get_or_insert_with(|| {
            let validators = self.inner.validators().to_vec();
            let proposer = validators
                .first()
                .map(|v| v.address)
                .unwrap_or(Address::ZERO);
            HotStuff2::new(proposer, validators)
        });
        hs.run_simulated_round(block_hash, height)
    }
}

/// A live gossip peer as reported by the network layer (address plus how
/// many seconds ago it was first and last heard from). Kept here so the RPC
/// layer can serve `mersennet_peers` without depending on the network crate.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PeerSnapshot {
    pub addr: String,
    pub first_seen_secs: u64,
    pub last_seen_secs: u64,
    /// True when this node has received packets from the peer itself.
    pub heard: bool,
}

/// Everything a block application mutates that consensus depends on — the
/// same set `commit_state` persists — plus the block counters. Cloned before
/// each block at the tip (the live state is a few thousand entries; the 12 GB
/// on disk is sled history).
#[derive(Debug)]
struct StateCheckpoint {
    /// Height this checkpoint precedes: the state *before* applying `height`.
    height: u64,
    evm_db: InMemoryDB,
    orders: MersennetOrdersState,
    bridge_orders_to_evm: crate::bridge::BridgeQueueSnapshot,
    bridge_evm_to_orders: crate::bridge::BridgeQueueSnapshot,
    base_fee: U256,
    /// Reward/participation accounting feeds balances, so it is part of
    /// consensus state.
    consensus: Consensus,
}

/// "Near the tip": a node this close to the network head takes checkpoints,
/// audits imports and treats competing blocks as a live split (further
/// behind it is replaying history).
const REORG_DEPTH: usize = 16;

/// How far back this node can roll its own blocks back by itself (fork
/// choice after a network split heals, finality on another branch): a full
/// checkpoint for each of the last `FINE_CHECKPOINTS` heights and one every
/// `CHECKPOINT_STRIDE` heights back to `ROLLBACK_WINDOW`. Between two, the
/// node restores the older one and re-applies its own blocks (it holds the
/// last 2,048 in memory). About 16 full copies in all, as before, for a
/// window 16 times deeper: a two-minute split (~60 blocks) heals by itself.
/// Deeper forks go to the snapshot heal (exit 6).
const ROLLBACK_WINDOW: u64 = 256;
const FINE_CHECKPOINTS: u64 = 8;
const CHECKPOINT_STRIDE: u64 = 32;
/// Fork-point discovery asks peers for blocks this far below the lowest
/// competing block it holds, each round, until the two branches' sibling
/// blocks (same parent) are both known here.
const FORK_PROBE_STEP: u64 = 64;

/// What `Engine::apply_finality_certificate` did with a peer's certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificateOutcome {
    /// The height is now finalized with the certificate's hash.
    Applied,
    /// Already finalized here with the same hash.
    AlreadyFinal,
    /// Finalized here with another hash (carried): refused.
    Conflicts(B256),
    /// Valid signatures carry less than the finality threshold: refused.
    Insufficient,
}

/// Fewest recent blocks a pruned node keeps (`engine.prune_keep_blocks` below
/// this is raised to it): far more than the restart window (1,024), the
/// in-memory chain (2,048) and the reorg depth, and ~5.5 hours of history for
/// peers catching up after a short outage. Archive nodes serve everything older.
pub const MIN_PRUNE_KEEP_BLOCKS: u64 = 10_000;
/// What `prune_history_step` raises `keep` to: the minimum, except in this
/// crate's unit tests, which prune a chain of a dozen blocks.
#[cfg(not(test))]
const PRUNE_KEEP_FLOOR: u64 = MIN_PRUNE_KEEP_BLOCKS;
#[cfg(test)]
const PRUNE_KEEP_FLOOR: u64 = 1;

/// The timestamp a height's failover clock counts from: the head's, unless
/// the head was stamped before its parent. A validator whose clock ran 74
/// minutes slow did that on 1 Nov, and every next leader counted the height
/// as pending since then, jumped from round 0 to round 553 and gave it up.
pub fn round_anchor(head_ts: u64, parent_ts: Option<u64>) -> u64 {
    parent_ts.map_or(head_ts, |p| head_ts.max(p))
}

/// From `timestamp_order_height` a block may not be stamped before its parent.
fn timestamp_in_order(from: Option<u64>, height: u64, ts: u64, parent_ts: Option<u64>) -> bool {
    match (from, parent_ts) {
        (Some(from), Some(parent)) if height >= from => ts >= parent,
        _ => true,
    }
}
/// Raw envelopes kept for relaying before the cache drops those of mined txs.
const RAW_TX_CACHE_SOFT_CAP: usize = 8192;
/// MRSN/USD (market 1) on chain 131071: on 6 Oct 2026 at 17:51 UTC one sweep
/// left its book with bids up to 143x its price, and positions are marked at
/// the last trade, so every account holding MRSN was frozen. Repaired once at
/// this height (expected Thu 8 Oct ~09:30 UTC) around $115 (priceScale 100);
/// positions entered on the broken book are re-entered at $115.
const MRSN_REPAIR: (u64, u64, u64) = (2_324_700, 1, 11_500);
/// Chain 131071 from block 2,324,702: liquidations closed positions in
/// whatever order each node's map gave them, and part of the nodes ended up
/// with 26 more units of bad debt and as much more fee credit for our keeper
/// (20,523 instead of 20,497). At every block of this window, a node still
/// holding 20,523 for the keeper gives both back, so every node agrees again
/// whenever it upgraded within the window. The keeper is not used again.
const REJOIN_WINDOW: (u64, u64) = (2_554_100, 2_850_900);
const REJOIN_KEEPER: Address = Address::new([
    0x28, 0x19, 0x85, 0xf1, 0xd7, 0x08, 0x6c, 0x38, 0x43, 0x40, 0xa5, 0x27, 0x89, 0x1d, 0x15, 0x06,
    0xea, 0x07, 0x30, 0x49,
]);
const REJOIN_KEEPER_COLLATERAL: u64 = 20_497;
const REJOIN_APART: u64 = 26;
/// Chain 131071: the test USDC is free to mint, so from this height it counts
/// for nothing as margin and is no longer accepted as collateral. Balances
/// already deposited stay with their owners and can be withdrawn.
const FREE_TOKEN_OFF: (u64, Address) = (
    2_670_700,
    Address::new([
        0xa4, 0x4b, 0x23, 0xd1, 0xd0, 0xc0, 0x13, 0x3d, 0xa7, 0x1d, 0xec, 0xe3, 0x99, 0xd5, 0xd5,
        0xad, 0xe6, 0xdd, 0x22, 0xd1,
    ]),
);
/// ARB/USD (market 5) on chain 131071 trades near $0.19 in the world, where
/// one tick at its scale of 100 ($0.01) is ~5% of the price, so it was quoted
/// at a fixed $100. At the mark switch it is relisted on $0.0001 ticks (scale
/// 10,000): positions close at the last trade first, so the price change
/// moves nobody's equity.
const ARB_RELIST: (u64, u64) = (5, 10_000);

#[derive(Debug)]
pub struct Engine {
    pub chain_id: u64,
    pub block_number: u64,
    pub base_fee: U256,
    pub coinbase: Address,
    pub gas_limit_per_block: u64,
    pub spec_id: SpecId,
    pub consensus: ConsensusEngine,
    pub fee_max_change_denominator: u64,
    /// Fee floor + split (consensus switch `fee_floor_height`, 0 = off).
    pub fee_floor_height: u64,
    /// Consensus switch (`None` = off): from this height every transaction in
    /// a block proves its sender and the block hash commits to it signed.
    signed_tx_height: Option<u64>,
    /// Consensus switch (`None` = off): from this height positions are marked
    /// at the bounded mark and the circuit breaker can halt a market.
    mark_price_height: Option<u64>,
    /// Consensus switch (`None` = off): from this height a block stamped
    /// before its parent is invalid.
    timestamp_order_height: Option<u64>,
    /// The finalized block that anchors the history below it (the chain's
    /// built-in `config::default_history_checkpoint`, `None` = every block
    /// from `signed_tx_height` must re-derive its hash). See
    /// `apply_imported_block`.
    history_checkpoint: Option<crate::config::HistoryCheckpoint>,
    pub min_base_fee: U256,
    pub fee_treasury_bps: u64,
    pub fee_proposer_bps: u64,
    pub fee_treasury: Option<Address>,
    pub fee_elasticity_multiplier: u64,
    pub fee_target_gas: u64,
    pub evm: EvmEngine,
    pub chain: Vec<Block>,
    #[allow(dead_code)]
    pub orders: OrdersEngine,
    #[allow(dead_code)]
    pub bridge: BridgeEngine,
    pub pending_events: Vec<DomainEvent>,
    mempool: Mempool,
    pub fba_engine: FBAEngine,
    pub commit_reveal: CommitRevealPool,
    pub flat_state: FlatState,
    pub market_maker: MarketMakerEngine,
    pub intent_engine: IntentEngine,
    pub encrypted_mempool: EncryptedMempool,
    pub mainnet_guard: MainnetGuard,
    pub aa_bundler: Bundler,
    pub invariant_checker: InvariantChecker,
    pub peer_count: std::sync::atomic::AtomicUsize,
    /// Live gossip peers as of the last discovery tick (for `mersennet_peers`).
    pub peer_list: Vec<PeerSnapshot>,

    // ───── Privacy redesign (Phase 4 wiring) ─────
    /// Master switch — gates `apply_shielded_tx`, the FBA tick, the
    /// SP1 prover hook, and the 0x7E EIP-2718 type-byte path.
    /// `false` until the hard fork activates (see ADR-018).
    pub privacy_mode_activated: bool,
    /// Gates the state-MUTATING transparent `mersennet_orders_*` JSON-RPC
    /// methods (addMarket / submitOrder / cancelOrder / depositCollateral /
    /// setMarginParams / liquidate), which act for an arbitrary `owner` with
    /// no signature. Convenient for testnet seeding (the market-maker bot),
    /// but it lets any caller trade or credit collateral as any address, so it
    /// MUST be `false` on mainnet — orders should arrive only as signed txs to
    /// the CLOB precompile. Read-only `mersennet_orders_*` queries are never
    /// gated by this flag. Defaults to `true` to preserve testnet behavior.
    pub allow_unsigned_orders_rpc: bool,
    /// Activation height for the privacy hard fork, set by genesis
    /// or governance. When `Some(h)` and `block_number >= h`, the
    /// engine auto-flips `privacy_mode_activated` to `true` at the
    /// start of the block-production loop.
    pub privacy_activation_height: Option<u64>,
    /// When set, block production fails closed if the post-fork SP1
    /// state proof cannot be produced.
    pub sp1_proof_required: bool,
    /// Canonical shielded-event root for the current block, computed
    /// in [`Engine::run_shielded_tick`] from the same
    /// `CanonicalShieldedEvent` list the SP1 executor re-derives. The
    /// block header reuses this so the host and zkVM agree on the
    /// `shielded_event_root` byte-for-byte (they must use the same
    /// encoding, not the `DomainEvent` serialization).
    shielded_tick_event_root: B256,
    /// Discrete-time uniform-price auction state per shielded
    /// market.
    pub shielded_orders: ShieldedOrdersEngine,
    /// Sealed-bid liquidation auctions (replaces address-keyed
    /// liquidation searches).
    pub liquidation_auction: LiquidationAuction,
    /// Shielded EVM envelope state: transparent balances, shielded
    /// transfers, shield/unshield bridge. Its `state` field
    /// (`ShieldedState`) is the **canonical** shielded note tree —
    /// every shielded subsystem mutates this single store via
    /// `&mut self.shielded_evm.state` to avoid double-bookkeeping.
    pub shielded_evm: ShieldedEvm,
    /// Threshold-encrypted mempool. Production builds inject a BLS
    /// provider via [`ThresholdMempool::with_provider`].
    pub threshold_mempool: ThresholdMempool,
    /// Disk-backed persistence for shielded subsystems. `None` if the
    /// engine was constructed in pure-memory mode (tests, benches).
    /// Writes happen at end-of-block when `privacy_mode_activated`.
    pub shielded_persistence: Option<ShieldedPersistence>,
    /// Distributed key generation coordinator for the threshold
    /// mempool. Tracks per-epoch ceremony status and produces the
    /// inputs the HotStuff-2 sub-round needs to drive the protocol.
    /// Lives on every node — non-validators observe + audit but do
    /// not contribute shares.
    pub dkg: crate::dkg::DkgCoordinator,
    /// Opt-in public contract code-hash attestations.
    pub code_publication_registry: CodePublicationRegistry,
    /// Buffer of gossiped blocks awaiting in-order application. Blocks
    /// can arrive out of order over UDP gossip; they are applied
    /// strictly by ascending height so every node re-executes the same
    /// sequence and converges on identical state (see `import_block`).
    import_buffer: std::collections::BTreeMap<u64, Block>,
    /// Raw RLP bytes of wallet-submitted (eth_sendRawTransaction) txs,
    /// keyed by canonical hash. Ethereum-format signatures verify against
    /// the EIP-155/typed signing hash, which peers cannot reconstruct from
    /// the parsed fields alone — so the relay attaches the raw envelope and
    /// receivers re-decode it (self-authenticating). In-memory only.
    raw_tx_cache: std::collections::HashMap<B256, Vec<u8>>,
    /// This node's validator address, if it runs as a validator. Set at
    /// boot from the node identity. Used for leader election (only the
    /// elected leader for a height/round produces that block) so
    /// validators no longer all produce competing blocks at the same
    /// height — the root cause of state-root divergence.
    local_validator: Option<Address>,
    /// BFT finality votes: height -> block_hash -> set of voter
    /// addresses. A block is finalized once voters representing >= 2/3
    /// of total stake have voted for it. Populated from signed `Vote`
    /// gossip messages routed in by the network layer.
    finality_votes: std::collections::HashMap<
        u64,
        std::collections::HashMap<B256, std::collections::HashSet<Address>>,
    >,
    /// Heights that reached a 2/3-stake quorum, with the winning hash.
    finalized_heights: std::collections::HashMap<u64, B256>,
    /// Highest block height ever observed from the network (gossip or sync),
    /// whether or not it applied locally. Used to gate block production: a
    /// validator that is behind the network head must NOT produce (it would
    /// fork off a stale height), it must sync first. This is the guard that
    /// stops a restarted/lagging validator from re-forking itself.
    highest_observed_height: u64,
    /// See `set_price_rescale`.
    price_scale_height: u64,
    price_rescales: Vec<(u64, u64)>,
    /// One-off market repair as (height, market, reference price).
    market_repair: Option<(u64, u64, u64)>,
    /// `(market, new_scale)` relisted at the mark switch (see `ARB_RELIST`).
    market_relist: Option<(u64, u64)>,
    /// (window, keeper, keeper collateral, amount apart): see `REJOIN_WINDOW`.
    rejoin: Option<((u64, u64), Address, U256, U256)>,
    /// (height, token): see `FREE_TOKEN_OFF`.
    free_token_off: Option<(u64, Address)>,
    /// When we last applied a block (produced or imported). Used to tell a
    /// real "catching up" state from a stalled network.
    last_block_applied_at: Option<std::time::Instant>,
    /// When we last rejected a block for a parent-hash mismatch. Diagnostic
    /// only: it cannot tell "I am forked" from "a peer is forked".
    fork_detected_at: Option<std::time::Instant>,
    /// Consensus state captured *before* applying each of the last
    /// `REORG_DEPTH` heights (what `commit_state` persists, plus the block
    /// counters). When finality lands on a different hash than the block we
    /// applied at that height, we roll back to the checkpoint and re-import
    /// the canonical block — fork choice by finality, no external heal.
    checkpoints: std::collections::VecDeque<StateCheckpoint>,
    /// Competing proposals seen for recent heights, so a finalized block we
    /// rejected as "duplicate height" can be applied straight after rollback.
    alt_blocks: std::collections::HashMap<u64, Vec<Block>>,
    /// Fork recovery. The signatures behind `finality_votes` (height -> hash
    /// -> voter -> signature): a quorum is kept as a finality certificate and
    /// served to peers that missed the votes.
    vote_sigs: std::collections::HashMap<
        u64,
        std::collections::HashMap<
            B256,
            std::collections::HashMap<Address, crate::finality_cert::VoteSig>,
        >,
    >,
    /// Height whose finality certificate this node needs from a peer: a block
    /// there does not extend our head and nothing finalized it locally.
    wanted_cert: Option<u64>,
    /// When a competing sibling was first seen for a height (tie-break grace).
    split_seen_at: std::collections::HashMap<u64, std::time::Instant>,
    /// Since when this node has been on a branch it can no longer roll back:
    /// past its checkpoints, finality or the tie-break chose another block.
    /// Cleared when a block we hold is finalized or a rollback succeeds. The
    /// watchdog exits 6 after a while so the service heals the state.
    unrecoverable_since: Option<std::time::Instant>,
}

impl Engine {
    pub fn new_with_state(chain_id: u64, path: impl AsRef<std::path::Path>) -> Self {
        Self::new_with_backend(chain_id, path, "sled")
    }

    pub fn new_with_backend(
        chain_id: u64,
        path: impl AsRef<std::path::Path>,
        backend: &str,
    ) -> Self {
        Self::new_with_backend_and_cache(
            chain_id,
            path,
            backend,
            crate::state::DEFAULT_STATE_CACHE_BYTES,
        )
    }

    /// `new_with_backend` with an explicit sled page-cache budget
    /// (`engine.state_cache_bytes`); ignored by the redb backend.
    pub fn new_with_backend_and_cache(
        chain_id: u64,
        path: impl AsRef<std::path::Path>,
        backend: &str,
        state_cache_bytes: u64,
    ) -> Self {
        let path_buf = path.as_ref().to_path_buf();
        // Both backends live in the same directory (sled: `db`, `conf`, `blobs/`;
        // redb: `mersennet.redb`), and the published snapshots are sled. A node
        // switched to redb on top of a restored snapshot silently ignores it
        // and replays from genesis (hours); say so.
        if backend == "redb"
            && path_buf.join("db").exists()
            && !path_buf.join("mersennet.redb").exists()
        {
            tracing::warn!(
                path = %path_buf.display(),
                "storage backend is redb but the state directory holds a sled database (the format of the published snapshots); redb starts EMPTY here and will replay the chain from genesis. To use the snapshot, set engine.storage_backend = \"sled\" (the public testnet default)."
            );
        }
        let state: Box<dyn StateBackend> = match backend {
            "redb" => {
                tracing::info!("initializing redb storage backend (ACID, pure-Rust)");
                Box::new(RedbState::open(&path_buf).expect("redb state DB open"))
            }
            _ => {
                tracing::info!(
                    cache_mib = state_cache_bytes / (1024 * 1024),
                    "initializing sled storage backend"
                );
                Box::new(
                    PersistentState::open_with_cache(&path_buf, state_cache_bytes)
                        .expect("sled state DB open"),
                )
            }
        };

        // Open the shielded persistence DB next to the EVM DB. It's
        // always present — pre-fork it stays empty.
        let shielded_persistence = ShieldedPersistence::open(&path_buf)
            .map_err(|e| {
                tracing::warn!(error = ?e, "shielded persistence open failed, continuing without disk-backed shielded state");
                e
            })
            .ok();

        let mut shielded_evm = ShieldedEvm::new();
        if let Some(p) = &shielded_persistence {
            match p.load_shielded_state() {
                Ok(Some(restored)) => {
                    tracing::info!("restored shielded state from disk");
                    shielded_evm.state = restored;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = ?e, "shielded state restore failed");
                }
            }
            match p.load_transparent_balances() {
                Ok(balances) => shielded_evm.transparent_balances = balances,
                Err(e) => tracing::warn!(error = ?e, "transparent-balance restore failed"),
            }
            match p.load_encrypted_note_payloads() {
                Ok(payloads) => shielded_evm.encrypted_note_payloads = payloads,
                Err(e) => tracing::warn!(error = ?e, "encrypted-note-payload restore failed"),
            }
            match p.load_viewing_grants() {
                Ok(grants) => shielded_evm.viewing_grants = grants,
                Err(e) => tracing::warn!(error = ?e, "viewing-grant restore failed"),
            }
            match p.load_viewing_grant_revocations() {
                Ok(revocations) => shielded_evm.viewing_grant_revocations = revocations,
                Err(e) => tracing::warn!(error = ?e, "viewing-grant revocation restore failed"),
            }
        }

        let mut db = InMemoryDB::default();
        state.load_into_db(&mut db).expect("state DB load");
        let mut mersennet_orders = MersennetOrdersState::new();
        state
            .load_mersennet_orders(&mut mersennet_orders)
            .expect("mersennet orders load");
        let mut bridge_orders_to_evm = BridgeQueue::new();
        let mut bridge_evm_to_orders = BridgeQueue::new();
        state
            .load_bridge_queues(&mut bridge_orders_to_evm, &mut bridge_evm_to_orders)
            .expect("bridge queues load");

        // Resume the chain at the persisted height instead of
        // re-producing from genesis. Without this, every restart resets
        // `block_number` to 1 while balances load from disk — an
        // inconsistent state that corrupts the chain and strands nodes
        // that restart after the rest of the fleet has advanced.
        // A commit that was cut off between its writes leaves account state
        // ahead of the recorded height; resuming would fail every import
        // with "nonce too low" and wedge the node. Refuse to start so the
        // watchdog restores the latest snapshot (or resyncs) instead.
        if let Ok(Some(h)) = state.interrupted_commit() {
            tracing::error!(
                height = h,
                "INTERRUPTED COMMIT: the last block commit did not complete; persisted state is inconsistent. \
                 The process was stopped in the middle of a block write (check the log just before this start for an OOM kill, a crash or a restart). \
                 Recover with the installer, which keeps keys and identity and restores the latest snapshot: \
                 curl -fsSL https://mersennet.com/downloads/install.sh | sudo bash -s -- --reset-state"
            );
            std::process::exit(78);
        }
        let resume_height = state.persisted_height().ok().flatten();
        let (start_block_number, restored_chain) = match resume_height {
            Some(h) if h >= 1 => {
                // Keep a bounded window of recent blocks in memory so
                // `latest_height`/`block_by_number` stay consistent and
                // recent history is queryable; older blocks remain on
                // disk via the state backend.
                let from = h.saturating_sub(1023).max(1);
                let blocks = state.load_blocks_range(from, h).unwrap_or_default();
                tracing::info!(
                    persisted_height = h,
                    next_block = h.saturating_add(1),
                    restored_blocks = blocks.len(),
                    "resuming chain from persisted height"
                );
                // The state is committed at `h`, so `h+1` is the next block to
                // execute — but the chain head we compare parents against is
                // whatever block record is on disk. If the record for `h`
                // itself is missing (a hard kill between `record_height` and
                // `store_block`; on redb nothing marked it), the head is `h-1`
                // and every block `h+1` fails the parent check while block `h`
                // is refused as "already applied": a permanent wedge (seen in
                // the field as persisted_height=487 / FORK DETECTED height=488).
                // `import_block` fills exactly that gap from block-sync without
                // re-executing; announce it so the operator knows what the
                // node is doing.
                let head_on_disk = blocks.last().map(|b| b.number);
                if head_on_disk != Some(h) {
                    metrics::increment_counter!("mersennet_resume_head_block_missing_total");
                    tracing::warn!(
                        persisted_height = h,
                        head_block_on_disk = head_on_disk.unwrap_or(0),
                        "block record at the persisted height is missing (interrupted write); state is at {h} — the block will be fetched from a peer and slotted in without re-execution",
                    );
                }
                // Integrity check for restored state (snapshots, heals): the
                // persisted state's Merkle root must equal the state root the
                // head block commits to. Since 2026-09-13 every producer's
                // root matches a fresh re-execution, so a mismatch means a
                // tampered or corrupted snapshot — or a lineage drift we want
                // to know about. Non-fatal for now (metric + error); made
                // fatal once the fleet has run clean for a while.
                if let Some(head) = blocks.iter().find(|b| b.number == h)
                    && head.state_root != B256::ZERO
                {
                    let computed = state.compute_state_root();
                    if computed != head.state_root {
                        metrics::increment_counter!("mersennet_resume_state_root_mismatch_total");
                        tracing::error!(
                            height = h,
                            computed = %computed,
                            header = %head.state_root,
                            "RESTORED STATE ROOT MISMATCH: persisted state does not match the head block's state root (the head's producer drifted, or this node's state or snapshot did: mersennet-check compares balances with the network)"
                        );
                        if RESUME_ROOT_CHECK_FATAL.load(std::sync::atomic::Ordering::Relaxed) {
                            tracing::error!(
                                "refusing to run on state that does not match the chain (engine.resume_root_check = fatal). Community node: re-run the installer with --reset-state. Fleet: the watchdog restores a snapshot."
                            );
                            std::process::exit(5);
                        }
                    } else {
                        tracing::info!(height = h, state_root = %computed, "restored state root matches the head block");
                    }
                }
                (h.saturating_add(1), blocks)
            }
            _ => (1, Vec::new()),
        };

        Self {
            chain_id,
            block_number: start_block_number,
            base_fee: U256::from(1),
            coinbase: Address::ZERO,
            gas_limit_per_block: 30_000_000,
            spec_id: SpecId::PRAGUE_EOF,
            consensus: ConsensusEngine {
                inner: Consensus::default(),
                network: NetworkSim::default(),
                hotstuff2: None,
            },
            fee_max_change_denominator: 8,
            fee_floor_height: 0,
            signed_tx_height: None,
            mark_price_height: None,
            timestamp_order_height: None,
            history_checkpoint: None,
            min_base_fee: U256::ZERO,
            fee_treasury_bps: 0,
            fee_proposer_bps: 0,
            fee_treasury: None,
            fee_elasticity_multiplier: 2,
            fee_target_gas: 15_000_000,
            evm: EvmEngine { state, db },
            chain: restored_chain,
            orders: OrdersEngine {
                state: mersennet_orders,
            },
            bridge: BridgeEngine {
                orders_to_evm: bridge_orders_to_evm,
                evm_to_orders: bridge_evm_to_orders,
            },
            pending_events: Vec::new(),
            mempool: Mempool::with_limits(10_000, 1_000, 1_000),
            fba_engine: FBAEngine::new(100),
            commit_reveal: CommitRevealPool::new(2),
            flat_state: FlatState::new(),
            market_maker: MarketMakerEngine::new(),
            intent_engine: IntentEngine::new(10, U256::ZERO),
            encrypted_mempool: EncryptedMempool::new(2, 3, 10_000),
            mainnet_guard: MainnetGuard::new(chain_id),
            aa_bundler: Bundler::new(10),
            invariant_checker: InvariantChecker::new(),
            peer_count: std::sync::atomic::AtomicUsize::new(0),
            peer_list: Vec::new(),

            // Privacy-redesign Phase 4 — off until the hard fork
            // flips the master switch (ADR-018). All subsystems live
            // in-memory; persistence is wired in Workstream A7.
            privacy_mode_activated: false,
            allow_unsigned_orders_rpc: true,
            privacy_activation_height: None,
            sp1_proof_required: false,
            shielded_tick_event_root: B256::ZERO,
            shielded_orders: ShieldedOrdersEngine::new(),
            liquidation_auction: LiquidationAuction::new(),
            shielded_evm,
            // 2-of-3 threshold by default; node operators override
            // the provider when joining a real committee (Workstream
            // D3).
            threshold_mempool: ThresholdMempool::new(2, 3, 10_000),
            shielded_persistence,
            // DKG coordinator with the production-default epoch
            // length. Operators override at boot via
            // `set_dkg_epoch_length` to match their chain's
            // block-time × desired-rotation cadence.
            dkg: crate::dkg::DkgCoordinator::new(crate::dkg::DEFAULT_EPOCH_LENGTH_BLOCKS),
            code_publication_registry: CodePublicationRegistry::default(),
            import_buffer: std::collections::BTreeMap::new(),
            highest_observed_height: 0,
            price_scale_height: 0,
            price_rescales: Vec::new(),
            market_repair: (chain_id == 131071).then_some(MRSN_REPAIR),
            rejoin: (chain_id == 131071).then_some((
                REJOIN_WINDOW,
                REJOIN_KEEPER,
                U256::from(REJOIN_KEEPER_COLLATERAL),
                U256::from(REJOIN_APART),
            )),
            free_token_off: (chain_id == 131071).then_some(FREE_TOKEN_OFF),
            market_relist: (chain_id == 131071).then_some(ARB_RELIST),
            last_block_applied_at: None,
            fork_detected_at: None,
            checkpoints: std::collections::VecDeque::new(),
            alt_blocks: std::collections::HashMap::new(),
            raw_tx_cache: std::collections::HashMap::new(),
            local_validator: None,
            finality_votes: std::collections::HashMap::new(),
            finalized_heights: std::collections::HashMap::new(),
            vote_sigs: std::collections::HashMap::new(),
            wanted_cert: None,
            split_seen_at: std::collections::HashMap::new(),
            unrecoverable_since: None,
        }
    }

    /// Flip the privacy hard-fork switch. Called at the activation
    /// block height (see ADR-018) after the node has synced past the
    /// genesis-of-privacy snapshot. Once `true`, the engine accepts
    /// `tx_type = 0x7E` transactions and runs the shielded subsystems
    /// inside `execute_block`.
    pub fn activate_privacy_mode(&mut self) {
        self.privacy_mode_activated = true;
        tracing::warn!(
            block = self.block_number,
            "Mersennet privacy hard fork activated — shielded tx type 0x7E now accepted"
        );
    }

    /// Block-level convenience: are shielded paths live?
    pub fn privacy_mode_activated(&self) -> bool {
        self.privacy_mode_activated
    }

    /// Enable/disable the unsigned state-mutating `mersennet_orders_*` RPC
    /// methods. Set from `mersennet_orders.allow_unsigned_orders_rpc` at
    /// startup; should be `false` on mainnet.
    pub fn set_allow_unsigned_orders_rpc(&mut self, allow: bool) {
        self.allow_unsigned_orders_rpc = allow;
    }

    /// Are unsigned, owner-spoofable `mersennet_orders_*` mutations allowed?
    pub fn allow_unsigned_orders_rpc(&self) -> bool {
        self.allow_unsigned_orders_rpc
    }

    // ───── BFT leader election + finality (Workstream A) ─────

    /// Register this node's validator address. Only set on validators.
    pub fn set_local_validator(&mut self, address: Address) {
        self.local_validator = Some(address);
    }

    pub fn local_validator(&self) -> Option<Address> {
        self.local_validator
    }

    /// The deterministic set of validator addresses, sorted so every
    /// node agrees on ordering regardless of insertion order.
    pub fn validator_addresses(&self) -> Vec<Address> {
        let mut v: Vec<Address> = self
            .consensus
            .validators()
            .iter()
            .map(|val| val.address)
            .collect();
        v.sort();
        v
    }

    // ─── Open validator set ────────────────────────────────────────────────

    pub fn set_validator_set_params(&mut self, params: crate::staking::ValidatorSetParams) {
        self.orders.state.staking.set_params(params);
    }

    /// Startup. The open set replaces the genesis set at every epoch boundary,
    /// but a fresh process starts from the genesis validators in its config.
    /// Reinstall the set that was active when the node stopped, otherwise a
    /// restarted validator computes a different leader schedule and reward
    /// split than the rest of the network until the next boundary (this is
    /// what happened on 2026-09-15 when the fleet was rolled with a fifth
    /// validator active). Stakes come from the node-local cache written at
    /// the transition; if the cache is missing or names a different set,
    /// fall back to the registry's current voting stakes.
    pub fn restore_consensus_set(&mut self) {
        let height = self.latest_height();
        let (members, fallback): (Vec<Address>, Vec<crate::consensus::Validator>) = {
            let st = &self.orders.state.staking;
            if !st.is_open_set_active(height) || st.active_set.is_empty() {
                return;
            }
            let members = st.active_set.clone();
            let fallback = members
                .iter()
                .map(|id| crate::consensus::Validator {
                    address: *id,
                    stake: st.voting_stake(*id),
                })
                .collect();
            (members, fallback)
        };
        let cached = self
            .evm
            .state
            .load_consensus_set()
            .ok()
            .flatten()
            .filter(|c| {
                let mut a: Vec<Address> = c.iter().map(|(x, _)| *x).collect();
                let mut m = members.clone();
                a.sort();
                m.sort();
                a == m
            });
        let from_cache = cached.is_some();
        let set: Vec<crate::consensus::Validator> = match cached {
            Some(c) => c
                .into_iter()
                .map(|(address, stake)| crate::consensus::Validator { address, stake })
                .collect(),
            None => fallback,
        };
        let active = set.len();
        self.consensus.replace_validators(set);
        tracing::info!(
            height,
            active,
            from_cache,
            "consensus set restored from the persisted active set"
        );
    }

    /// Runs at the first block of every epoch once the open set is active
    /// (and once at the activation height): judges the past epoch, then
    /// recomputes the active set from the registry and installs it as the
    /// consensus validator set. Identical on producer and importer.
    fn maybe_epoch_transition(&mut self, height: u64) {
        if !self.epoch_transition_due(height) {
            return;
        }
        let st = &self.orders.state.staking;
        if st.registry.is_empty() {
            // First activation: the genesis validators become registry
            // entries with their consensus stake as self-stake.
            let genesis: Vec<(Address, U256)> = self
                .consensus
                .validators()
                .iter()
                .map(|v| (v.address, v.stake))
                .collect();
            self.orders.state.staking.seed_genesis(&genesis, height);
        }
        let transition = self.orders.state.staking.epoch_transition(height);
        let new_set: Vec<crate::consensus::Validator> = transition
            .active_set
            .iter()
            .map(|id| crate::consensus::Validator {
                address: *id,
                stake: self.orders.state.staking.voting_stake(*id),
            })
            .collect();
        if !new_set.is_empty() {
            let snapshot: Vec<(Address, U256)> =
                new_set.iter().map(|v| (v.address, v.stake)).collect();
            self.consensus.replace_validators(new_set);
            if let Err(err) = self.evm.state.save_consensus_set(&snapshot) {
                tracing::warn!(%err, "could not cache the consensus set");
            }
        }
        metrics::increment_counter!("mersennet_epoch_transitions_total");
        tracing::info!(
            height,
            epoch = transition.epoch,
            active = transition.active_set.len(),
            jailed = transition.jailed.len(),
            removed = transition.removed.len(),
            rotated = transition.rotated.len(),
            "epoch transition: validator set recomputed"
        );
    }

    /// The first block of an epoch (or the activation height) whose
    /// transition this node has not applied yet.
    fn epoch_transition_due(&self, height: u64) -> bool {
        let st = &self.orders.state.staking;
        if !st.is_open_set_active(height) {
            return false;
        }
        let epoch_blocks = st.params.epoch_blocks.max(1);
        if height != st.params.activation_height && !height.is_multiple_of(epoch_blocks) {
            return false;
        }
        st.active_set.is_empty() || st.current_epoch != height / epoch_blocks
    }

    /// The set the transition for `height` will install, while it is due.
    /// The first block of an epoch is authenticated and its slots counted
    /// after that transition, which runs inside the block; a node deciding
    /// whether to propose it has not run it yet. Electing from the set still
    /// in place made the old rotation's leader propose: everyone ahead of it
    /// in the new rotation was charged a missed slot, and a leader that had
    /// just left the set had its block refused.
    fn pending_epoch_rotation(&self, height: u64) -> Option<Vec<Address>> {
        let st = &self.orders.state.staking;
        if st.registry.is_empty() || !self.epoch_transition_due(height) {
            return None;
        }
        let set = st.clone().epoch_transition(height).active_set;
        (!set.is_empty()).then_some(set)
    }

    /// Leader-slot accounting for jailing: the proposer took height `height`
    /// at the smallest round where it leads; every leader for an earlier
    /// round missed its slot. Deterministic from (height, proposer, set).
    fn record_leader_slots(&mut self, height: u64, proposer: Address) {
        if !self.orders.state.staking.is_open_set_active(height) {
            return;
        }
        let mut missed = Vec::new();
        for round in 0..MAX_LEADER_ROUND_WINDOW {
            match self.leader_for_height(height, round) {
                Some(l) if l == proposer => break,
                Some(l) => missed.push(l),
                None => return,
            }
        }
        self.orders.state.staking.record_slots(proposer, &missed);
    }

    /// Deterministic leader for a given block height and failover round.
    /// Stake is equal per genesis validator, so a simple stake-agnostic
    /// rotation over the sorted set is fair and unambiguous. `round`
    /// advances only when the current leader fails to produce in time,
    /// rotating to the next validator so a dead leader cannot halt the
    /// chain.
    pub fn leader_for_height(&self, height: u64, round: u64) -> Option<Address> {
        let vs = self.leader_rotation(height);
        if vs.is_empty() {
            return None;
        }
        let idx = (height.wrapping_add(round) % vs.len() as u64) as usize;
        Some(vs[idx])
    }

    /// The active set minus validators benched for the rest of the epoch
    /// (`bench_height` reached, >= 3 leader slots missed and misses at least a
    /// tenth of what they proposed). Derived from the registry counters every
    /// node maintains from block data, so every node computes the same
    /// rotation; never empties the rotation.
    fn leader_rotation(&self, height: u64) -> Vec<Address> {
        if let Some(next) = self.pending_epoch_rotation(height) {
            return next;
        }
        let vs = self.validator_addresses();
        let st = &self.orders.state.staking;
        let bh = st.params.bench_height;
        if bh == 0 || height < bh || vs.len() <= 1 {
            return vs;
        }
        let kept: Vec<Address> = vs.iter().copied().filter(|a| !st.is_benched(*a)).collect();
        if kept.is_empty() { vs } else { kept }
    }

    /// Validators currently out of the leader rotation (RPC/UI).
    pub fn benched_validators(&self, height: u64) -> Vec<Address> {
        let st = &self.orders.state.staking;
        if st.params.bench_height == 0 || height < st.params.bench_height {
            return Vec::new();
        }
        self.validator_addresses()
            .into_iter()
            .filter(|a| st.is_benched(*a))
            .collect()
    }

    /// Is this node the elected leader for `(height, round)`?
    pub fn is_leader(&self, height: u64, round: u64) -> bool {
        match (self.local_validator, self.leader_for_height(height, round)) {
            (Some(me), Some(leader)) => me == leader,
            _ => false,
        }
    }

    fn finality_threshold(&self) -> U256 {
        let total = self.consensus.total_stake();
        if total.is_zero() {
            return U256::ZERO;
        }
        total
            .saturating_mul(U256::from(2u64))
            .checked_div(U256::from(3u64))
            .unwrap_or(U256::ZERO)
            .saturating_add(U256::from(1u64))
    }

    fn stake_of(&self, addr: Address) -> U256 {
        self.consensus
            .validators()
            .iter()
            .find(|v| v.address == addr)
            .map(|v| v.stake)
            .unwrap_or(U256::ZERO)
    }

    /// Record a finality vote for `(height, block_hash)` from `voter`.
    /// Returns `true` when this vote pushes the block to a >= 2/3-stake
    /// quorum (i.e. the height just finalized). Votes from non-validators
    /// are ignored by the caller (which verifies the signature first).
    pub fn record_finality_vote(&mut self, height: u64, block_hash: B256, voter: Address) -> bool {
        // Only count known validators.
        if self.stake_of(voter).is_zero() {
            return false;
        }
        if self.finalized_heights.contains_key(&height) {
            return false;
        }
        // Conflicting votes: a validator that already voted for a DIFFERENT
        // hash at this height. Two honest causes exist in this protocol —
        // a failover round after the round-0 proposal timed out, and a node
        // that healed onto the canonical branch after voting on a fork — so a
        // second vote is not proof of a safety fault. Never count both toward
        // a quorum: a vote that agrees with the block we applied supersedes a
        // stale one; otherwise the first vote stands and the new one is
        // dropped. Nothing is slashed here: evidence observed from gossip is
        // not the same on every node, and applying it locally would change the
        // consensus set non-deterministically (that is what forked the fleet
        // after each "equivocation" this weekend). Slashing for double-signing
        // only happens through evidence carried in blocks.
        let local_hash = self.block_by_number(height).map(|b| b.hash);
        let mut stale_hashes: Vec<B256> = Vec::new();
        if let Some(per_hash) = self.finality_votes.get(&height) {
            stale_hashes = per_hash
                .iter()
                .filter(|(h, voters)| **h != block_hash && voters.contains(&voter))
                .map(|(h, _)| *h)
                .collect();
        }
        if !stale_hashes.is_empty() {
            metrics::increment_counter!("mersennet_bft_conflicting_vote_total");
            let agrees_with_local = local_hash == Some(block_hash);
            tracing::warn!(
                height,
                validator = %voter,
                new_hash = %block_hash,
                previous_hash = %stale_hashes[0],
                supersedes = agrees_with_local,
                "conflicting vote at one height (failover round or healed node); not slashing"
            );
            if !agrees_with_local {
                return false;
            }
            if let Some(per_hash) = self.finality_votes.get_mut(&height) {
                for h in &stale_hashes {
                    if let Some(voters) = per_hash.get_mut(h) {
                        voters.remove(&voter);
                    }
                }
            }
        }
        let voters_snapshot: Vec<Address> = {
            let per_hash = self.finality_votes.entry(height).or_default();
            let voters = per_hash.entry(block_hash).or_default();
            voters.insert(voter);
            voters.iter().copied().collect()
        };

        let voted_stake = voters_snapshot
            .iter()
            .fold(U256::ZERO, |acc, a| acc.saturating_add(self.stake_of(*a)));

        let threshold = self.finality_threshold();
        if !threshold.is_zero() && voted_stake >= threshold {
            self.finalized_heights.insert(height, block_hash);
            self.keep_finality_certificate(height, block_hash);
            if self.wanted_cert == Some(height) {
                self.wanted_cert = None;
            }
            // Fork choice: if we applied a different block at this height,
            // the network has overruled us — roll back and follow.
            let local = self.block_by_number(height).map(|b| b.hash);
            if local == Some(block_hash) {
                // One of our blocks is final: whatever conflict we saw is over.
                self.unrecoverable_since = None;
            } else if local.is_some() && !self.reorg_to_finalized(height, block_hash) {
                self.mark_unrecoverable();
            }
            // After a rollback to this height we are not yet back on the
            // finalized chain (its parent may differ too), so a heal already
            // asked for stands; finality on one of our blocks clears it.
            // Bound memory: drop vote-tracking for heights well behind.
            let cutoff = height.saturating_sub(256);
            self.finality_votes.retain(|h, _| *h >= cutoff);
            self.finalized_heights.retain(|h, _| *h >= cutoff);
            self.vote_sigs.retain(|h, _| *h >= cutoff);
            metrics::increment_counter!("mersennet_bft_finalized_total");
            tracing::info!(height, block_hash = %block_hash, "block finalized by 2/3 stake quorum");
            return true;
        }
        false
    }

    /// Has `height` reached a 2/3-stake finality quorum?
    pub fn is_height_finalized(&self, height: u64) -> bool {
        self.finalized_heights.contains_key(&height)
    }

    /// The finalized block hash for `height`, if any.
    pub fn finalized_hash(&self, height: u64) -> Option<B256> {
        self.finalized_heights.get(&height).copied()
    }

    /// The highest block of our chain that a 2/3-stake quorum finalized
    /// (finality covers its ancestors): the RPC's "finalized" and "safe"
    /// block. Readers that must never see a block undone (indexers, points)
    /// follow this instead of the head: after a network split heals, the
    /// side that lost rolls back its unfinalized blocks. None until this
    /// process has seen a quorum.
    pub fn latest_finalized_height(&self) -> Option<u64> {
        let mut heights: Vec<(u64, B256)> = self
            .finalized_heights
            .iter()
            .map(|(h, f)| (*h, *f))
            .collect();
        heights.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        heights
            .into_iter()
            .find(|(h, f)| self.block_by_number(*h).map(|b| b.hash) == Some(*f))
            .map(|(h, _)| h)
    }

    /// `record_finality_vote` with the vote's signature, so a quorum can be
    /// kept as a finality certificate and served to peers (fork recovery).
    /// The caller recovered `voter` from `sig` (gossip) or signed it itself.
    pub fn record_signed_finality_vote(
        &mut self,
        height: u64,
        block_hash: B256,
        voter: Address,
        sig: crate::finality_cert::VoteSig,
    ) -> bool {
        if !self.stake_of(voter).is_zero() && !self.finalized_heights.contains_key(&height) {
            self.vote_sigs
                .entry(height)
                .or_default()
                .entry(block_hash)
                .or_default()
                .insert(voter, sig);
        }
        self.record_finality_vote(height, block_hash, voter)
    }

    /// Store the certificate of a height that just finalized, when the
    /// signatures held for its hash carry the quorum on their own (a vote
    /// recorded without its signature does not count toward a certificate).
    fn keep_finality_certificate(&mut self, height: u64, block_hash: B256) {
        let Some(sigs) = self.vote_sigs.get(&height).and_then(|m| m.get(&block_hash)) else {
            return;
        };
        let signed_stake = sigs
            .keys()
            .fold(U256::ZERO, |acc, a| acc.saturating_add(self.stake_of(*a)));
        let threshold = self.finality_threshold();
        if threshold.is_zero() || signed_stake < threshold {
            return;
        }
        let cert = crate::finality_cert::FinalityCertificate {
            height,
            block_hash,
            votes: sigs.values().copied().collect(),
        };
        if let Err(err) = self
            .evm
            .state
            .store_finality_certificate(height, &cert.to_bytes())
        {
            tracing::warn!(height, %err, "could not store the finality certificate");
        }
    }

    /// The finality certificate of `height`, if this node kept one (the last
    /// `finality_cert::CERT_KEEP_HEIGHTS` heights it finalized), for a peer.
    pub fn finality_certificate(
        &self,
        height: u64,
    ) -> Option<crate::finality_cert::FinalityCertificate> {
        self.evm
            .state
            .load_finality_certificate(height)
            .ok()
            .flatten()
            .and_then(|b| crate::finality_cert::FinalityCertificate::from_bytes(&b))
            .filter(|c| c.height == height)
    }

    /// Apply a finality certificate a peer sent: every signature is checked,
    /// only validators' stake counts, and the quorum rule is the one live
    /// votes go through. A certificate for another hash than the one already
    /// finalized here at that height is refused.
    pub fn apply_finality_certificate(
        &mut self,
        cert: &crate::finality_cert::FinalityCertificate,
    ) -> CertificateOutcome {
        if let Some(finalized) = self.finalized_hash(cert.height) {
            return if finalized == cert.block_hash {
                CertificateOutcome::AlreadyFinal
            } else {
                CertificateOutcome::Conflicts(finalized)
            };
        }
        let votes = cert.verified_votes();
        let stake = votes.iter().fold(U256::ZERO, |acc, (a, _)| {
            acc.saturating_add(self.stake_of(*a))
        });
        let threshold = self.finality_threshold();
        if threshold.is_zero() || stake < threshold {
            return CertificateOutcome::Insufficient;
        }
        for (signer, sig) in votes {
            self.record_signed_finality_vote(cert.height, cert.block_hash, signer, sig);
        }
        if self.finalized_hash(cert.height) == Some(cert.block_hash) {
            tracing::warn!(
                height = cert.height,
                block_hash = %cert.block_hash,
                "finality certificate from a peer: the network finalized this block; following it"
            );
            CertificateOutcome::Applied
        } else {
            CertificateOutcome::Insufficient
        }
    }

    /// The height whose finality certificate this node should ask peers for:
    /// a block there did not extend our head and nothing finalized it here.
    pub fn wanted_certificate(&self) -> Option<u64> {
        self.wanted_cert
            .filter(|h| *h >= self.block_number && self.finalized_hash(*h).is_none())
    }

    /// Fork-point discovery: the height from which to ask peers for blocks
    /// when another branch is in sight (a block that does not extend our head,
    /// or a competing block whose parent is not ours), so that the sibling at
    /// the height where the branches part is known here and the tie-break can
    /// compare the two. After a partition heals, gossip only carries new
    /// blocks and block-sync only asks above our head: without this, neither
    /// side would ever see the other's block at the fork point.
    pub fn fork_probe_height(&self) -> Option<u64> {
        let depth = FORK_PROBE_STEP;
        let mut lowest: Option<u64> = self.wanted_certificate();
        for (h, alts) in &self.alt_blocks {
            if self.finalized_hash(*h).is_some() {
                continue;
            }
            let our_parent = h
                .checked_sub(1)
                .and_then(|p| self.block_by_number(p))
                .map(|b| b.hash);
            if alts.iter().any(|b| Some(b.parent_hash) != our_parent) {
                lowest = Some(lowest.map_or(*h, |l| l.min(*h)));
            }
        }
        lowest.map(|h| {
            h.saturating_sub(depth)
                .max(self.block_number.saturating_sub(ROLLBACK_WINDOW))
                .max(1)
        })
    }

    fn mark_unrecoverable(&mut self) {
        if self.unrecoverable_since.is_none() {
            self.unrecoverable_since = Some(std::time::Instant::now());
        }
    }

    /// This node has been on a branch it can no longer roll back for at least
    /// `min_secs` (finality or the tie-break chose another block below its
    /// checkpoints): only a state heal helps. The watchdog exits with 6.
    pub fn needs_heal(&self, min_secs: u64) -> bool {
        self.unrecoverable_since
            .is_some_and(|t| t.elapsed().as_secs() >= min_secs)
    }

    /// Fork choice for a split nothing has finalized: after a network
    /// partition heals each side holds its own branch, and a failover race
    /// leaves two blocks at one height. Every node prefers, between two
    /// branches that part at the same height (sibling blocks with the same
    /// parent): the one whose blocks were proposed by validators with more
    /// stake (a partition side with more stake; never a lone validator's
    /// private branch over a real side), then the longer one, then the lower
    /// hash at the height where they part. The rule depends only on the two
    /// branches, so every node that sees both picks the same one. A node on
    /// the losing branch rolls back to the fork point (ROLLBACK_WINDOW) and
    /// applies the winner; its validators vote the winner's blocks above the
    /// heights they already voted, so finality resumes without anyone voting
    /// twice at a height (finality on a block covers its ancestors). Fork
    /// choice only: block validity and votes are unchanged; a finalized block
    /// always wins (`record_finality_vote`). Returns the height and the two
    /// hashes there when it switched.
    pub fn resolve_unfinalized_split(
        &mut self,
        grace: std::time::Duration,
    ) -> Option<(u64, B256, B256)> {
        // Far behind the network (catching up after a restart), the heights we
        // hold are history whose votes this node never saw, not a split at the
        // tip. They cannot be switched (no checkpoint) and must not count as
        // an unresolved split either.
        let catching_up =
            self.highest_observed_height > self.latest_height().saturating_add(ROLLBACK_WINDOW);
        let mut heights: Vec<u64> = self.alt_blocks.keys().copied().collect();
        heights.sort_unstable();
        self.split_seen_at
            .retain(|h, _| heights.binary_search(h).is_ok());
        let window_floor = self.block_number.saturating_sub(ROLLBACK_WINDOW);
        // A lower height where the two branches part (sibling blocks) owns
        // the competing blocks above it.
        let mut fork_point_below = false;
        for h in heights {
            if self.finalized_hash(h).is_some() {
                continue;
            }
            let Some(ours) = self.block_by_number(h).cloned() else {
                continue;
            };
            // A finalized descendant of ours makes ours canonical.
            if self
                .finalized_heights
                .iter()
                .any(|(k, f)| *k > h && self.block_by_number(*k).map(|b| b.hash) == Some(*f))
            {
                continue;
            }
            let Some(seen) = self.split_seen_at.get(&h).copied() else {
                continue;
            };
            let alts: Vec<Block> = self.alt_blocks.get(&h).cloned().unwrap_or_default();
            let authentic =
                |e: &Self, b: &Block| b.hash != ours.hash && e.fork_candidate_authentic(b);
            let siblings: Vec<Block> = alts
                .iter()
                .filter(|b| b.parent_hash == ours.parent_hash && authentic(self, b))
                .cloned()
                .collect();
            let ours_branch: Vec<Block> = {
                let mut v: Vec<Block> = self
                    .chain
                    .iter()
                    .filter(|b| b.number >= h)
                    .cloned()
                    .collect();
                v.sort_by_key(|b| b.number);
                v
            };
            if siblings.is_empty() {
                // The other branch parts below what we can still see (deeper
                // than this node can roll back): only a heal helps, and only
                // the side that clearly lost may take it. Both sides see just
                // the window's part of each branch and their lengths race, so
                // length and hash decide nothing here: a finalized block or
                // more proposer stake does. Two equal halves split for longer
                // than the window wait for an operator (reset one side).
                // Walks whole branches: once, not every second after the
                // node has asked for its heal.
                if !fork_point_below
                    && self.unrecoverable_since.is_none()
                    && h <= window_floor.saturating_add(CHECKPOINT_STRIDE)
                    && !catching_up
                    && seen.elapsed() >= grace.saturating_mul(10)
                {
                    let deeper = alts
                        .iter()
                        .filter(|b| b.parent_hash != ours.parent_hash && authentic(self, b))
                        .map(|b| self.competitor_branch(b.clone()))
                        .any(|theirs| self.branch_outweighs(&theirs, &ours_branch));
                    if deeper {
                        self.mark_unrecoverable();
                    }
                }
                continue;
            }
            fork_point_below = true;
            if seen.elapsed() < grace {
                // The lowest split decides; wait for it rather than look higher.
                return None;
            }
            let theirs = siblings
                .into_iter()
                .map(|b| self.competitor_branch(b))
                .reduce(|a, b| if self.branch_beats(&b, &a) { b } else { a })
                .expect("at least one sibling");
            if !self.branch_beats(&theirs, &ours_branch) {
                continue;
            }
            if !self.can_roll_back_to(h) {
                // A restart since, or deeper than the window: if the split
                // outlasts ten grace periods, only a heal helps.
                if !catching_up && seen.elapsed() >= grace.saturating_mul(10) {
                    self.mark_unrecoverable();
                }
                return None;
            }
            let winner = theirs[0].hash;
            metrics::increment_counter!("mersennet_tiebreak_switch_total");
            tracing::warn!(
                height = h,
                ours = %ours.hash,
                winner = %winner,
                our_blocks = ours_branch.len(),
                their_blocks = theirs.len(),
                "FORK CHOICE: two branches part at an unfinalized height; following the one with more proposer stake (then the longer, then the lower hash), as every node does"
            );
            if !self.rollback_to(h) {
                self.mark_unrecoverable();
                return None;
            }
            self.import_buffer.retain(|k, _| *k >= h);
            for b in theirs {
                let n = b.number;
                if let Some(alts) = self.alt_blocks.get_mut(&n) {
                    alts.retain(|a| a.hash != b.hash);
                }
                self.import_buffer.remove(&n);
                if let Err(err) = self.apply_imported_block(b) {
                    // Block-sync supplies the rest of the branch.
                    tracing::warn!(height = n, %err, "fork choice: stopped applying the winning branch");
                    break;
                }
            }
            // Keep the blocks we left (finality may still pick them) and give
            // their transactions back to the mempool.
            for b in &ours_branch {
                for tx in &b.transactions {
                    let _ = self.submit_tx(tx.clone());
                }
                self.remember_alt_block(b.clone());
            }
            self.unrecoverable_since = None;
            self.fork_detected_at = None;
            self.wanted_cert = None;
            // A grace period on the new branch before this fork is weighed
            // again: its validators' votes and blocks land first.
            self.split_seen_at.insert(h, std::time::Instant::now());
            return Some((h, ours.hash, winner));
        }
        None
    }

    /// The other branch that starts with `first` (a block we do not hold at
    /// its height): `first` and then, height by height, the competing block
    /// we know (remembered or buffered) whose parent is the previous one.
    fn competitor_branch(&self, first: Block) -> Vec<Block> {
        let mut branch = vec![first];
        loop {
            let last = branch.last().expect("non-empty");
            let (next_height, parent) = (last.number + 1, last.hash);
            let next = self
                .alt_blocks
                .get(&next_height)
                .and_then(|alts| alts.iter().find(|b| b.parent_hash == parent).cloned())
                .or_else(|| {
                    self.import_buffer
                        .get(&next_height)
                        .filter(|b| b.parent_hash == parent)
                        .cloned()
                });
            match next {
                Some(b) if self.fork_candidate_authentic(&b) => branch.push(b),
                _ => break,
            }
        }
        branch
    }

    /// Whether a block of another branch may enter fork choice: a block of
    /// this chain whose hash re-derives, signed by a staked validator. Not
    /// the leader schedule: who leads a height depends on that branch's own
    /// history (a split benches each side's absent validators on the other
    /// side, so each side's rotation leaves out the other side's leaders).
    /// The block is checked in full when it is applied after the rollback.
    fn fork_candidate_authentic(&self, block: &Block) -> bool {
        self.counts_toward_network_head(block)
    }

    /// Fork choice between two branches that part at the same height (see
    /// `resolve_unfinalized_split`): true when `a` beats `b`. A branch holding
    /// a finalized block wins; then proposer stake, length, lower hash.
    fn branch_beats(&self, a: &[Block], b: &[Block]) -> bool {
        if self.branch_outweighs(a, b) {
            return true;
        }
        if self.branch_outweighs(b, a) {
            return false;
        }
        if a.len() != b.len() {
            return a.len() > b.len();
        }
        match (a.first(), b.first()) {
            (Some(x), Some(y)) => x.hash < y.hash,
            _ => false,
        }
    }

    /// The decisive part of fork choice: `a` holds a finalized block and `b`
    /// does not, or (neither or both) `a` was proposed by more stake.
    fn branch_outweighs(&self, a: &[Block], b: &[Block]) -> bool {
        let finalized = |branch: &[Block]| {
            branch
                .iter()
                .any(|blk| self.finalized_hash(blk.number) == Some(blk.hash))
        };
        let (fa, fb) = (finalized(a), finalized(b));
        if fa != fb {
            return fa;
        }
        let weight = |branch: &[Block]| {
            let proposers: std::collections::BTreeSet<Address> =
                branch.iter().map(|blk| blk.proposer).collect();
            proposers
                .into_iter()
                .fold(U256::ZERO, |acc, p| acc.saturating_add(self.stake_of(p)))
        };
        weight(a) > weight(b)
    }

    /// Set the scheduled activation height for the privacy hard
    /// fork. Genesis migration and governance both call this. Once
    /// `block_number >= height`, the engine auto-flips the master
    /// switch on the next `execute_block`.
    pub fn set_privacy_activation_height(&mut self, height: u64) {
        self.privacy_activation_height = Some(height);
        tracing::info!(
            activation_height = height,
            "privacy activation height scheduled"
        );
    }

    pub fn set_sp1_proof_required(&mut self, required: bool) {
        self.sp1_proof_required = required;
    }

    /// Configure the DKG epoch length, in blocks. The privacy
    /// testnet ships with a 1800-block (~6 min @ 200 ms blocks)
    /// epoch for faster rotation testing; mainnet uses
    /// [`crate::dkg::DEFAULT_EPOCH_LENGTH_BLOCKS`].
    pub fn set_dkg_epoch_length(&mut self, blocks: u64) {
        self.dkg.epoch_length_blocks = blocks;
        tracing::info!(epoch_length_blocks = blocks, "DKG epoch length configured");
    }

    /// Internal: called from the block-production loop to honour the
    /// scheduled activation height. Returns `true` iff the master
    /// switch was just flipped on this call.
    pub(crate) fn auto_activate_privacy_if_scheduled(&mut self) -> bool {
        if self.privacy_mode_activated {
            return false;
        }
        if let Some(h) = self.privacy_activation_height
            && self.block_number >= h
        {
            self.activate_privacy_mode();
            self.sp1_proof_required = true;
            return true;
        }
        false
    }

    pub fn latest_height(&self) -> u64 {
        self.chain.last().map(|block| block.number).unwrap_or(0)
    }

    /// Highest block height seen from the network (may be ahead of our applied
    /// head if we are syncing or wedged).
    /// Whether a received block may raise the network head this node
    /// believes in. That height decides whether the node produces, takes
    /// checkpoints and resolves forks, and it never goes down, so it moves
    /// only for a block of this chain, signed by a current validator, whose
    /// hash re-derives from its contents. A block that fails any of these is
    /// still handed to the ordinary import path, which refuses or buffers it.
    /// Setups without validators (single node, development) keep the old
    /// behaviour.
    fn counts_toward_network_head(&self, block: &Block) -> bool {
        if self.consensus.validators().is_empty() {
            return true;
        }
        if block.chain_id != self.chain_id {
            return false;
        }
        let Some((r, s, y)) = block.proposer_sig else {
            return false;
        };
        let Ok(signer) = crypto::recover_block_proposer(block.number, block.hash, r, s, y) else {
            return false;
        };
        signer == block.proposer
            && !self.stake_of(signer).is_zero()
            && self.header_commits_to_hash(block)
    }

    pub fn highest_observed_height(&self) -> u64 {
        self.highest_observed_height
    }

    /// True while this node has recently rejected blocks for a parent-hash
    /// mismatch. Diagnostic only (see `fork_detected_at`).
    pub fn is_forked(&self) -> bool {
        self.fork_detected_at
            .map(|t| t.elapsed().as_secs() < 120)
            .unwrap_or(false)
    }

    /// Capture the pre-application state for `height` (the block about to be
    /// produced or imported). Only at the tip: a node replaying history has
    /// finalized blocks and nothing to roll back.
    fn checkpoint_before(&mut self, height: u64) {
        // Drop any checkpoint at or above this height (re-application after
        // a rollback, or a stale entry) and anything too deep.
        self.checkpoints.retain(|c| c.height < height);
        // Every height for the last few blocks, then one per stride (see
        // ROLLBACK_WINDOW): a deeper window for the same memory. The oldest
        // one is kept too while inside the window: on a young chain, or right
        // after a restart, it is the only one below a fork that started
        // before the first stride height.
        let oldest = self.checkpoints.iter().map(|c| c.height).min();
        self.checkpoints.retain(|c| {
            let age = height - c.height;
            age < FINE_CHECKPOINTS
                || (age <= ROLLBACK_WINDOW
                    && (c.height.is_multiple_of(CHECKPOINT_STRIDE) || Some(c.height) == oldest))
        });
        self.checkpoints.push_back(StateCheckpoint {
            height,
            evm_db: self.evm.db.clone(),
            orders: self.orders.state.clone(),
            bridge_orders_to_evm: self.bridge.orders_to_evm.snapshot(),
            bridge_evm_to_orders: self.bridge.evm_to_orders.snapshot(),
            base_fee: self.base_fee,
            consensus: self.consensus.inner.clone(),
        });
        self.alt_blocks
            .retain(|h, _| *h + ROLLBACK_WINDOW >= height);
    }

    /// Remember a competing proposal for a height we already hold, so it can
    /// be applied immediately if finality picks it over ours.
    fn remember_alt_block(&mut self, block: Block) {
        let height = block.number;
        let entry = self.alt_blocks.entry(height).or_default();
        if entry.len() < 4 && !entry.iter().any(|b| b.hash == block.hash) {
            entry.push(block);
            // Starts the tie-break grace (resolve_unfinalized_split).
            self.split_seen_at
                .entry(height)
                .or_insert_with(std::time::Instant::now);
        }
    }

    /// Whether a block applied at `height` gets a checkpoint first: every
    /// height near the network head, every `CHECKPOINT_STRIDE`th within the
    /// rollback window of it.
    fn checkpoint_due(&self, height: u64) -> bool {
        let behind = self.highest_observed_height.saturating_sub(height);
        behind <= REORG_DEPTH as u64
            || (behind <= ROLLBACK_WINDOW && height.is_multiple_of(CHECKPOINT_STRIDE))
    }

    /// Whether the state before `height` can be restored here: a checkpoint
    /// taken before `height`, or an older one plus our own blocks from it up
    /// to `height - 1` to re-apply.
    fn can_roll_back_to(&self, height: u64) -> bool {
        if height == 0 || height >= self.block_number {
            return false;
        }
        if self.checkpoints.iter().any(|c| c.height == height) {
            return true;
        }
        let Some(base) = self
            .checkpoints
            .iter()
            .map(|c| c.height)
            .filter(|h| *h < height)
            .max()
        else {
            return false;
        };
        (base..height).all(|n| self.chain.iter().any(|b| b.number == n))
    }

    /// Restore the state before `height` and drop our blocks from `height`
    /// on: from the checkpoint taken before `height`, or from an older one
    /// and our own blocks re-applied up to `height - 1` (sparse checkpoints,
    /// see ROLLBACK_WINDOW). Afterwards `block_number == height`. False (and
    /// nothing changed) when no checkpoint reaches; false after a failed
    /// re-application too, then the node is marked for a heal.
    fn rollback_to(&mut self, height: u64) -> bool {
        if !self.can_roll_back_to(height) {
            return false;
        }
        let base = if self.checkpoints.iter().any(|c| c.height == height) {
            height
        } else {
            self.checkpoints
                .iter()
                .map(|c| c.height)
                .filter(|h| *h < height)
                .max()
                .expect("checked by can_roll_back_to")
        };
        let mut replay: Vec<Block> = self
            .chain
            .iter()
            .filter(|b| b.number >= base && b.number < height)
            .cloned()
            .collect();
        replay.sort_by_key(|b| b.number);
        let pos = self
            .checkpoints
            .iter()
            .position(|c| c.height == base)
            .expect("base checkpoint exists");
        let cp = self.checkpoints.remove(pos).expect("position exists");
        self.restore_checkpoint(cp);
        self.chain.retain(|b| b.number < base);
        self.block_number = base;
        // The replay re-takes the checkpoints it would take anyway; the base
        // stays too, or a second rollback below the replayed heights (a node
        // behind the head takes only the sparse ones) would find none.
        if base < height && !self.checkpoint_due(base) {
            self.checkpoint_before(base);
        }
        for b in replay {
            let n = b.number;
            if let Err(err) = self.apply_imported_block(b) {
                tracing::error!(
                    height = n,
                    %err,
                    "re-applying our own block during a rollback failed; the node needs a state resync"
                );
                self.mark_unrecoverable();
                return false;
            }
        }
        self.block_number == height
    }

    /// The ancestry of a finalized block's parent (`height`, `hash`; not our
    /// block there) through the competing blocks we hold, walked down by
    /// parent hash until it joins our chain. Returns the lowest height whose
    /// finalized block is not ours (where to roll back to), that block's
    /// hash, and the competing blocks found (finality covers them too).
    fn finalized_ancestry(&self, height: u64, hash: B256) -> (u64, B256, Vec<Block>) {
        let (mut h, mut want) = (height, hash);
        let mut found = Vec::new();
        while h > 0 {
            let Some(b) = self
                .alt_blocks
                .get(&h)
                .and_then(|alts| alts.iter().find(|b| b.hash == want))
                .filter(|b| self.header_commits_to_hash(b))
                .cloned()
            else {
                break;
            };
            let parent = b.parent_hash;
            found.push(b);
            let below = h - 1;
            if self.block_by_number(below).map(|x| x.hash) == Some(parent)
                || self.finalized_hash(below).is_some_and(|f| f != parent)
            {
                // Joins our chain here (or conflicts with finality: stop).
                break;
            }
            h = below;
            want = parent;
        }
        (h, want, found)
    }

    /// Finality chose `finalized_hash` at `height` but we applied a different
    /// block there: roll back to the checkpoint taken before `height`, drop
    /// the orphaned blocks, and re-apply the canonical block if we have it
    /// (block-sync backfills otherwise). Returns false if the fork is deeper
    /// than our checkpoints — the watchdog's snapshot heal covers that.
    fn reorg_to_finalized(&mut self, height: u64, finalized_hash: B256) -> bool {
        if !self.can_roll_back_to(height) {
            metrics::increment_counter!("mersennet_reorg_too_deep_total");
            tracing::error!(
                height,
                %finalized_hash,
                window = ROLLBACK_WINDOW,
                "FORK DETECTED beyond reorg depth: finality conflicts with a block we can no longer roll back; state resync needed"
            );
            return false;
        }
        let orphaned: Vec<Block> = self
            .chain
            .iter()
            .filter(|b| b.number >= height)
            .cloned()
            .collect();
        let local_hash = orphaned.first().map(|b| b.hash).unwrap_or(B256::ZERO);
        if !self.rollback_to(height) {
            return false;
        }
        // Give the orphaned blocks' transactions back to the mempool so they
        // are not lost if the canonical block did not include them.
        for b in &orphaned {
            for tx in &b.transactions {
                // Re-validated against the rolled-back state; duplicates of
                // txs the canonical block already includes are rejected on
                // nonce and simply dropped.
                let _ = self.submit_tx(tx.clone());
            }
        }
        self.import_buffer.retain(|h, _| *h >= height);
        self.fork_detected_at = None;
        metrics::increment_counter!("mersennet_reorg_total");
        tracing::warn!(
            height,
            %local_hash,
            %finalized_hash,
            rolled_back = orphaned.len(),
            "REORG: finality chose a different block at this height; rolled back to the checkpoint and following the canonical chain"
        );

        // Apply the finalized block right away if we saw it as a competitor.
        if let Some(alts) = self.alt_blocks.remove(&height)
            && let Some(canon) = alts.into_iter().find(|b| b.hash == finalized_hash)
        {
            self.import_block(canon);
        }
        true
    }

    /// Put back the state captured before `cp.height` and persist it at
    /// `cp.height - 1`, so a crash right after resumes there instead of on
    /// the undone block. The caller fixes up `chain` and `block_number`.
    fn restore_checkpoint(&mut self, cp: StateCheckpoint) {
        let height = cp.height;
        self.evm.db = cp.evm_db;
        self.orders.state = cp.orders;
        self.bridge.orders_to_evm.restore(cp.bridge_orders_to_evm);
        self.bridge.evm_to_orders.restore(cp.bridge_evm_to_orders);
        self.base_fee = cp.base_fee;
        self.consensus.inner = cp.consensus;
        self.checkpoints.retain(|c| c.height < height);
        let prev = height.saturating_sub(1);
        if let Err(err) = self
            .evm
            .state
            .begin_commit(prev)
            .and_then(|_| {
                self.evm.state.commit_state(
                    &self.evm.db,
                    &self.orders.state,
                    &self.bridge.orders_to_evm,
                    &self.bridge.evm_to_orders,
                    prev,
                )
            })
            .and_then(|_| self.evm.state.end_commit())
        {
            tracing::error!(%err, height, "failed to persist rolled-back state");
        }
        // Flat (RPC read) cache mirrors the committed EVM state; rebuild it.
        self.rebuild_flat_state(prev);
    }

    /// Undo a block this node executed and committed at `height` (it has
    /// not been stored or appended): back to the state before it, persisted
    /// at `height - 1`, so the next block offered for `height` applies on the
    /// right state.
    fn undo_block(&mut self, height: u64) {
        match self.checkpoints.iter().position(|c| c.height == height) {
            Some(pos) => {
                let cp = self.checkpoints.remove(pos).expect("position exists");
                self.restore_checkpoint(cp);
            }
            None => tracing::error!(
                height,
                "no checkpoint to undo the block from; the node needs a state resync"
            ),
        }
    }

    fn rebuild_flat_state(&mut self, height: u64) {
        let mut account_changes = Vec::new();
        for (addr, info) in self.evm.db.accounts.iter() {
            account_changes.push((
                *addr,
                FlatAccount {
                    balance: info.info.balance,
                    nonce: info.info.nonce,
                    code_hash: info.info.code_hash,
                    storage_root: B256::ZERO,
                },
            ));
        }
        let changeset = StateChangeset {
            account_changes,
            storage_changes: Vec::new(),
            code_changes: Vec::new(),
        };
        let root = self.evm.state.compute_state_root();
        let _ = self.flat_state.commit_block(height, root, changeset);
    }

    /// Seconds since this node last applied a block, if it ever did.
    pub fn secs_since_last_applied(&self) -> Option<u64> {
        self.last_block_applied_at.map(|t| t.elapsed().as_secs())
    }

    /// When this node last applied a block (produced or imported), if it ever did.
    pub fn last_block_applied_at(&self) -> Option<std::time::Instant> {
        self.last_block_applied_at
    }

    /// True if the network head is ahead of our applied head — i.e. we are
    /// behind (syncing) or wedged on a fork. A validator in this state must
    /// not produce: its next block would build on a stale head and fork the
    /// chain (the restarted-validator re-fork failure mode). It should sync
    /// to the canonical head first. `slack` tolerates the normal 1-block race
    /// where we are the elected proposer for `head+1` and haven't produced yet.
    pub fn is_behind_network(&self, slack: u64) -> bool {
        if self.highest_observed_height <= self.latest_height().saturating_add(slack) {
            return false;
        }
        // "Behind" is only meaningful while blocks keep arriving. The
        // high-water mark never decreases, so a minority fork advertising a
        // higher height (validator 2 building alone after a split, Sep 12)
        // would otherwise convince every honest validator it was behind and
        // stop all production for good — a permanent halt with no reorg to
        // resolve it. If nothing has been applied for a few round timeouts,
        // the network is stalled, not ahead of us: allow production.
        // > 2 leader-timeout rounds (the producer rotates every ~19s).
        const STALL_SECS: u64 = 45;
        match self.secs_since_last_applied() {
            Some(secs) if secs > STALL_SECS => {
                metrics::increment_counter!("mersennet_behind_override_stalled_total");
                false
            }
            _ => true,
        }
    }

    pub fn block_by_number(&self, number: u64) -> Option<&Block> {
        self.chain.iter().find(|block| block.number == number)
    }

    /// The time the height after `head` has been pending since, for the
    /// leaders' failover clock: see [`round_anchor`].
    pub fn round_anchor_at(&self, head: u64) -> Option<u64> {
        let ts = self.block_by_number(head)?.timestamp;
        let parent = head.checked_sub(1).and_then(|p| self.block_by_number(p));
        Some(round_anchor(ts, parent.map(|b| b.timestamp)))
    }

    /// Fetch a block by height from the in-memory window, falling back to
    /// the on-disk store for older heights. Returns an owned `Block`.
    ///
    /// The in-memory `chain` is bounded to a recent window (see
    /// `trim_chain_window`) to cap memory, so historical lookups — block
    /// explorers, and crucially peer block-sync — must read from disk.
    /// Without this, a node more than a window behind could never be
    /// served the missing range and would strand.
    pub fn get_block(&self, number: u64) -> Option<Block> {
        if let Some(b) = self.chain.iter().find(|block| block.number == number) {
            return Some(b.clone());
        }
        if number < self.block_floor() {
            return None;
        }
        self.evm.state.load_block(number).ok().flatten()
    }

    /// Lowest block height this node still stores: 0 on an archive node,
    /// `head + 1 - engine.prune_keep_blocks` (give or take a step) on a pruned
    /// one. Below it every block read answers "not held".
    pub fn block_floor(&self) -> u64 {
        self.evm.state.block_floor().ok().flatten().unwrap_or(0)
    }

    /// One step of history pruning (`engine.prune_keep_blocks` = `keep`,
    /// raised to `MIN_PRUNE_KEEP_BLOCKS`): delete up to `batch` of the oldest
    /// stored blocks below `head + 1 - keep`, with their history-index entries.
    /// Returns the new floor, or `None` when nothing is due. Blocks are not in
    /// the state root, so this never touches consensus. Cheap enough to run
    /// under the engine lock between consensus work, like the index backfill.
    pub fn prune_history_step(&self, keep: u64, batch: u64) -> Result<Option<u64>> {
        let keep = keep.max(PRUNE_KEEP_FLOOR);
        let target = self.latest_height().saturating_add(1).saturating_sub(keep);
        let floor = self.block_floor();
        if target <= floor {
            return Ok(None);
        }
        let to = target.min(floor.saturating_add(batch.max(1)));
        self.evm.state.prune_blocks(floor, to)?;
        Ok(Some(to))
    }

    /// Block by hash: the in-memory window first, then the persisted
    /// history index (hash → height) and the on-disk block store.
    pub fn get_block_by_hash(&self, hash: B256) -> Option<Block> {
        if let Some(b) = self.chain.iter().find(|block| block.hash == hash) {
            return Some(b.clone());
        }
        let number = self.evm.state.block_number_by_hash(hash).ok().flatten()?;
        self.get_block(number).filter(|b| b.hash == hash)
    }

    /// Transaction by canonical hash with its block and index: the in-memory
    /// window first, then the persisted history index (tx hash → height,
    /// index) and the on-disk block store.
    pub fn find_transaction_located(&self, hash: B256) -> Option<(Block, u64)> {
        for block in &self.chain {
            if let Some(i) = block
                .transactions
                .iter()
                .position(|tx| tx.canonical_hash() == hash)
            {
                return Some((block.clone(), i as u64));
            }
        }
        let (number, index) = self.evm.state.tx_location(hash).ok().flatten()?;
        let block = self.get_block(number)?;
        let index = block
            .transactions
            .get(index as usize)
            .filter(|tx| tx.canonical_hash() == hash)
            .map(|_| index as u64)
            .or_else(|| {
                block
                    .transactions
                    .iter()
                    .position(|tx| tx.canonical_hash() == hash)
                    .map(|i| i as u64)
            })?;
        Some((block, index))
    }

    /// Every block in `from..=to` (inclusive, clamped to the tip), from the
    /// in-memory window when present and the on-disk store otherwise. Callers
    /// cap the range (`eth_getLogs` allows 10,000 blocks per query).
    pub fn blocks_in_range(&self, from: u64, to: u64) -> Vec<Block> {
        let tip = self.latest_height();
        let to = to.min(tip);
        if from > to {
            return Vec::new();
        }
        // Nothing below the pruning floor is stored (`eth_getLogs` refuses
        // such a range before it gets here).
        let from = from.max(self.block_floor());
        if from > to {
            return Vec::new();
        }
        let window_start = self.chain.first().map(|b| b.number).unwrap_or(u64::MAX);
        let mut out = Vec::with_capacity((to - from + 1) as usize);
        if from < window_start {
            let disk_to = to.min(window_start.saturating_sub(1));
            if let Ok(blocks) = self.evm.state.load_blocks_range(from, disk_to) {
                out.extend(blocks);
            }
        }
        out.extend(
            self.chain
                .iter()
                .filter(|b| b.number >= from && b.number <= to)
                .cloned(),
        );
        out
    }

    /// Lowest height whose blocks are known to be in the history index.
    /// `None` until the first backfill step records it.
    pub fn history_index_floor(&self) -> Option<u64> {
        self.evm.state.history_index_floor().ok().flatten()
    }

    /// One step of the history-index backfill: index up to `batch` blocks
    /// below the current floor (blocks stored by releases before the index
    /// existed), walking downwards so recent history becomes addressable
    /// first. Returns the new floor, or `None` once genesis is indexed. Cheap
    /// enough to run under the engine lock between consensus work.
    pub fn backfill_history_index_step(&self, batch: u64) -> Result<Option<u64>> {
        let floor = match self.evm.state.history_index_floor()? {
            Some(f) => f,
            None => {
                // Blocks from this height on are indexed as they are stored
                // (store_block writes the index); everything below is not.
                let start = self.latest_height().saturating_add(1);
                self.evm.state.set_history_index_floor(start)?;
                start
            }
        };
        // On a pruned node there is nothing to index below the block floor.
        let block_floor = self.block_floor();
        if floor <= block_floor {
            return Ok(None);
        }
        let low = floor.saturating_sub(batch).max(block_floor);
        let blocks = self.evm.state.load_blocks_range(low, floor - 1)?;
        for block in &blocks {
            self.evm.state.index_block(block)?;
        }
        self.evm.state.set_history_index_floor(low)?;
        Ok(if low <= block_floor { None } else { Some(low) })
    }

    /// Cap the in-memory chain to a recent window. Older blocks remain on
    /// disk (served via `get_block`). Prevents the unbounded RAM growth
    /// that otherwise accumulates one `Block` per height for the life of
    /// the process.
    fn trim_chain_window(&mut self) {
        const IN_MEMORY_CHAIN_WINDOW: usize = 2048;
        if self.chain.len() > IN_MEMORY_CHAIN_WINDOW {
            let excess = self.chain.len() - IN_MEMORY_CHAIN_WINDOW;
            self.chain.drain(0..excess);
        }
    }

    pub fn set_fee_market_params(
        &mut self,
        gas_limit_per_block: u64,
        elasticity_multiplier: u64,
        max_change_denominator: u64,
    ) {
        self.gas_limit_per_block = gas_limit_per_block;
        self.fee_elasticity_multiplier = elasticity_multiplier.max(1);
        self.fee_max_change_denominator = max_change_denominator.max(1);
        self.fee_target_gas = gas_limit_per_block / self.fee_elasticity_multiplier;
    }

    /// Fee floor and split from `fee_floor_height` (0 = off). `treasury_bps`
    /// and `proposer_bps` are shares of the base fee a block collects; the
    /// rest is burned.
    pub fn set_fee_floor_params(
        &mut self,
        fee_floor_height: u64,
        min_base_fee_wei: u64,
        treasury_bps: u64,
        proposer_bps: u64,
        treasury: Option<Address>,
    ) {
        self.fee_floor_height = fee_floor_height;
        self.min_base_fee = U256::from(min_base_fee_wei);
        self.fee_treasury_bps = treasury_bps.min(10_000);
        self.fee_proposer_bps = proposer_bps.min(10_000 - self.fee_treasury_bps);
        self.fee_treasury = treasury;
    }

    /// The base fee floor in force at `height` (zero before the switch).
    pub fn base_fee_floor_at(&self, height: u64) -> U256 {
        if self.fee_floor_height > 0 && height >= self.fee_floor_height {
            self.min_base_fee
        } else {
            U256::ZERO
        }
    }

    /// Split of the base fee collected by a block at `height`:
    /// `(treasury, proposer, burned)` in wei. Zero before the switch except
    /// the burn, which is everything (revm's default).
    pub fn fee_split(&self, height: u64, base_fee: U256, gas_used: u64) -> (U256, U256, U256) {
        let collected = base_fee.saturating_mul(U256::from(gas_used));
        if !(self.fee_floor_height > 0 && height >= self.fee_floor_height) {
            return (U256::ZERO, U256::ZERO, collected);
        }
        let share = |bps: u64| collected.saturating_mul(U256::from(bps)) / U256::from(10_000u64);
        let treasury = if self.fee_treasury.is_some() {
            share(self.fee_treasury_bps)
        } else {
            U256::ZERO
        };
        let proposer = share(self.fee_proposer_bps);
        (
            treasury,
            proposer,
            collected.saturating_sub(treasury).saturating_sub(proposer),
        )
    }

    /// Credit the treasury and proposer shares of the base fee a block
    /// collected. revm burned the whole base fee during execution (it debits
    /// senders and credits nobody), so this re-mints the two shares onto
    /// their recipients; the remainder stays burned. Runs identically on
    /// the producer and every importer — same height, base fee, gas and
    /// registry — so the state roots agree.
    fn apply_fee_split(&mut self, height: u64, base_fee: U256, gas_used: u64, proposer: Address) {
        let (treasury_share, proposer_share, _burned) = self.fee_split(height, base_fee, gas_used);
        if let Some(treasury) = self.fee_treasury {
            self.credit_balance(treasury, treasury_share);
        }
        if !proposer_share.is_zero() {
            let recipient = self.orders.state.staking.reward_recipient(proposer, height);
            self.credit_balance(recipient, proposer_share);
        }
    }

    /// Add `amount` to `recipient` outside transaction execution (rewards,
    /// fee shares). Writes straight into the cache entry: a recipient that
    /// was only ever *read* before (an RPC balance query loads a missing
    /// address as `AccountState::NotExisting`) must become an existing
    /// account, or `basic()` keeps answering "no account" and the commit
    /// skips it — the credit would be invisible on this node only, and its
    /// state root would part from the network's.
    fn credit_balance(&mut self, recipient: Address, amount: U256) {
        if amount.is_zero() {
            return;
        }
        self.evm.state.mark_dirty(recipient);
        let account = self.evm.db.accounts.entry(recipient).or_default();
        if account.account_state == revm::db::AccountState::NotExisting {
            account.account_state = revm::db::AccountState::Touched;
        }
        account.info.balance = account.info.balance.saturating_add(amount);
    }

    pub fn set_unbonding_period(&mut self, period: u64) {
        self.consensus.set_unbonding_period(period);
    }

    pub fn set_round_timeout_ms(&mut self, timeout_ms: u64) {
        self.consensus.set_round_timeout_ms(timeout_ms);
    }

    pub fn set_slashing_bps(&mut self, double_sign_bps: u64, timeout_bps: u64) {
        self.consensus
            .set_slashing_bps(double_sign_bps, timeout_bps);
    }

    pub fn set_slashing_escalation(&mut self, step_bps: u64, max_bps: u64) {
        self.consensus.set_slashing_escalation(step_bps, max_bps);
    }

    pub fn set_miss_precommit(&mut self, validator: Address) {
        self.consensus.set_miss_precommit(validator);
    }

    pub fn set_token_economics(
        &mut self,
        max_supply: U256,
        initial_reward_per_block: U256,
        halving_interval: u64,
    ) {
        self.consensus
            .set_token_economics(max_supply, initial_reward_per_block, halving_interval);
    }

    pub fn set_mempool_limits(&mut self, max_total: usize, max_per_sender: usize, bump_bps: u64) {
        self.mempool
            .update_limits(max_total, max_per_sender, bump_bps);
    }

    pub fn set_bridge_limits(&mut self, max_queue_len: Option<usize>) {
        self.bridge.orders_to_evm.set_max_len(max_queue_len);
        self.bridge.evm_to_orders.set_max_len(max_queue_len);
    }

    fn record_event(&mut self, event: DomainEvent) {
        if self.privacy_mode_activated && !event.is_privacy_safe_after_activation() {
            return;
        }
        self.pending_events.push(event);
    }

    pub fn domain_events_in_range(
        &self,
        from_block: u64,
        to_block: u64,
        domain: Option<&str>,
        kind: Option<&str>,
    ) -> Vec<DomainEventRecord> {
        let mut records = Vec::new();
        for block in &self.chain {
            if block.number < from_block || block.number > to_block {
                continue;
            }
            for (index, event) in block.domain_events.iter().enumerate() {
                if let Some(domain) = domain
                    && event.domain() != domain
                {
                    continue;
                }
                if let Some(kind) = kind
                    && event.kind() != kind
                {
                    continue;
                }
                records.push(DomainEventRecord {
                    block_number: block.number,
                    event_index: index as u64,
                    event: event.clone(),
                });
            }
        }
        records
    }

    pub fn mersennet_orders_add_market(
        &mut self,
        symbol: impl Into<String>,
        tick_size: U256,
        lot_size: U256,
    ) -> MarketId {
        let symbol = symbol.into();
        let market_id = self
            .orders
            .state
            .add_market(symbol.clone(), tick_size, lot_size);
        self.record_event(DomainEvent::MersennetOrders(
            MersennetOrdersEvent::MarketAdded {
                market_id,
                symbol,
                tick_size,
                lot_size,
            },
        ));
        market_id
    }

    pub fn mersennet_orders_submit_order(
        &mut self,
        owner: Address,
        market: MarketId,
        side: Side,
        price: U256,
        size: U256,
        tif: TimeInForce,
    ) -> Result<OrderOutcome, MersennetOrdersError> {
        let outcome = self
            .orders
            .state
            .submit_order(owner, market, side, price, size, tif)?;
        self.record_event(DomainEvent::MersennetOrders(
            MersennetOrdersEvent::OrderSubmitted {
                order_id: outcome.order_id,
                owner,
                market_id: market,
                side,
                price,
                size,
                tif,
                filled: outcome.filled,
                remaining: outcome.remaining,
            },
        ));
        for trade in &outcome.trades {
            self.record_event(DomainEvent::MersennetOrders(MersennetOrdersEvent::Trade {
                taker: trade.taker,
                maker: trade.maker,
                market_id: trade.market,
                side: trade.side,
                price: trade.price,
                size: trade.size,
            }));
        }
        Ok(outcome)
    }

    pub fn mersennet_orders_cancel_order(&mut self, order_id: OrderId) -> Option<Order> {
        let order = self.orders.state.cancel_order(order_id);
        if let Some(order) = &order {
            self.record_event(DomainEvent::MersennetOrders(
                MersennetOrdersEvent::OrderCancelled {
                    order_id: order.id,
                    owner: order.owner,
                    market_id: order.market,
                },
            ));
        }
        order
    }

    #[allow(dead_code)]
    /// Consensus switch for agent delegation on the CLOB precompile (0 = off).
    pub fn set_agent_delegation_height(&mut self, height: u64) {
        self.orders.state.agent_delegation_height = height;
    }

    /// Height of the in-place market rescale (0 = none configured).
    pub fn price_scale_height(&self) -> u64 {
        self.price_scale_height
    }

    /// Settlement switch: MRSN collateral units, PnL settled to collateral,
    /// margin parameters — from `height` (0 = off).
    pub fn set_settlement_params(&mut self, height: u64, initial_bps: u64, maintenance_bps: u64) {
        self.orders.state.settlement_height = height;
        self.orders.state.settlement_initial_margin_bps = initial_bps;
        self.orders.state.settlement_maintenance_margin_bps = maintenance_bps;
        // A node restarting after the switch must not fall back to the
        // pre-switch margin parameters from `mersennet_orders.*_margin_bps`.
        if self.orders.state.units_migrated {
            self.orders
                .state
                .set_margin_params(initial_bps, maintenance_bps);
        }
    }

    /// At `settlement_height`, before the block's transactions: divide the
    /// wei-backed balances by 1e18 once and arm the margin parameters.
    /// Idempotent through the persisted `units_migrated` flag.
    fn maybe_settlement_switch(&mut self, height: u64) {
        let switch = self.orders.state.settlement_height;
        if switch == 0 || height < switch || self.orders.state.units_migrated {
            return;
        }
        if self.orders.state.migrate_units_to_mrsn() {
            tracing::info!(
                height,
                initial_margin_bps = self.orders.state.initial_margin_bps,
                maintenance_margin_bps = self.orders.state.maintenance_margin_bps,
                "settlement switch: collateral units are now MRSN, realized PnL settles to collateral"
            );
        }
    }

    pub fn set_signed_tx_height(&mut self, height: Option<u64>) {
        self.signed_tx_height = height;
    }

    pub fn set_mark_price_height(&mut self, height: Option<u64>) {
        self.mark_price_height = height;
    }

    pub fn mark_price_height(&self) -> Option<u64> {
        self.mark_price_height
    }

    pub fn set_timestamp_order_height(&mut self, height: Option<u64>) {
        self.timestamp_order_height = height;
    }

    /// The chain's history checkpoint (`config::default_history_checkpoint`).
    pub fn set_history_checkpoint(&mut self, checkpoint: Option<crate::config::HistoryCheckpoint>) {
        self.history_checkpoint = checkpoint;
    }

    pub fn history_checkpoint(&self) -> Option<crate::config::HistoryCheckpoint> {
        self.history_checkpoint
    }

    pub fn timestamp_order_height(&self) -> Option<u64> {
        self.timestamp_order_height
    }

    fn signed_txs_at(&self, height: u64) -> bool {
        self.signed_tx_height.is_some_and(|from| height >= from)
    }

    /// Does `tx` prove that `from` signed it? A transaction with an envelope
    /// is exactly what the envelope decodes to (the decoder recovers the
    /// signer); one without carries a signature in the native scheme.
    fn tx_proves_sender(&self, tx: &Transaction) -> bool {
        let Some(raw) = &tx.raw else {
            return self.verify_tx_signature(tx).is_ok();
        };
        let Ok(signed) = crypto::decode_raw_signed_tx(raw) else {
            return false;
        };
        let d = &signed.tx;
        let same_payload = || match (&d.shielded_payload, &tx.shielded_payload) {
            (None, None) => true,
            (Some(a), Some(b)) => bincode::serialize(a).ok() == bincode::serialize(b).ok(),
            _ => false,
        };
        d.from == tx.from
            && d.to == tx.to
            && d.value == tx.value
            && d.data == tx.data
            && d.nonce == tx.nonce
            && d.gas_limit == tx.gas_limit
            && d.gas_price == tx.gas_price
            && d.chain_id == tx.chain_id
            && d.tx_type == tx.tx_type
            && d.signature == tx.signature
            && d.hash == tx.hash
            && same_payload()
    }

    /// Consensus switch: precompiles authorise on the call frame's caller (0 = off).
    pub fn set_revert_reasons_height(&mut self, height: u64) {
        precompiles::set_revert_reasons_height(height);
    }

    /// Consensus switch: from this height a reverted call frame also undoes
    /// the precompiles' changes inside it (0 = off).
    pub fn set_precompile_rollback_height(&mut self, height: u64) {
        precompiles::set_precompile_rollback_height(height);
    }

    pub fn set_frame_caller_height(&mut self, height: u64) {
        precompiles::set_frame_caller_height(height);
    }

    /// Consensus switch for in-place market rescaling (0 = off).
    pub fn set_price_rescale(&mut self, height: u64, rescales: Vec<(u64, u64)>) {
        self.price_scale_height = height;
        self.price_rescales = rescales;
    }

    /// At exactly `price_scale_height`, before the block's transactions, apply
    /// the configured rescales. Deterministic from state + config, idempotent
    /// (a market already at the target scale is a no-op), so producer and
    /// importers agree and a restart mid-height cannot double-apply.
    pub fn set_rejoin(&mut self, rejoin: Option<((u64, u64), Address, U256, U256)>) {
        self.rejoin = rejoin;
    }

    pub fn set_free_token_off(&mut self, off: Option<(u64, Address)>) {
        self.free_token_off = off;
    }

    /// Consensus step at `FREE_TOKEN_OFF`, before the block's transactions:
    /// the token's weight drops to zero in the persisted registry.
    fn maybe_free_token_off(&mut self, height: u64) {
        let Some((at, token)) = self.free_token_off else {
            return;
        };
        if height == at && self.orders.state.stop_counting_collateral_asset(token) {
            tracing::warn!(height, %token, "collateral token no longer counts as margin");
        }
    }

    /// Consensus step at every block of the rejoin window, before the block's
    /// transactions: see `REJOIN_WINDOW`.
    fn maybe_rejoin(&mut self, height: u64) {
        let Some(((from, to), keeper, expected, apart)) = self.rejoin else {
            return;
        };
        if height < from || height > to {
            return;
        }
        if self
            .orders
            .state
            .take_back_apart_credit(keeper, expected, apart)
        {
            tracing::warn!(
                height,
                %keeper,
                %apart,
                "rejoined: the keeper credit and the bad debt this node held apart are given back"
            );
        }
    }

    pub fn set_market_repair(&mut self, repair: Option<(u64, u64, u64)>) {
        self.market_repair = repair;
    }

    /// Consensus step at the repair height: the market's resting orders priced
    /// outside 0.3x-3x of the reference are cancelled, positions entered
    /// outside that band and the mark are reset to the reference. Collateral
    /// and position sizes do not change.
    fn maybe_market_repair(&mut self, height: u64) {
        let Some((at, market, reference)) = self.market_repair else {
            return;
        };
        if height != at {
            return;
        }
        let reference = U256::from(reference);
        let (cancelled, reentered) = self.orders.state.repair_market(
            crate::mersennet_orders::MarketId(market),
            reference,
            reference * U256::from(3u64) / U256::from(10u64),
            reference * U256::from(3u64),
        );
        tracing::warn!(
            height,
            market,
            cancelled,
            reentered,
            %reference,
            "market repaired: out-of-band orders cancelled, out-of-band entries and the mark reset"
        );
    }

    pub fn set_market_relist(&mut self, relist: Option<(u64, u64)>) {
        self.market_relist = relist;
    }

    /// Consensus step at the mark switch, before the block's transactions:
    /// see `ARB_RELIST`. Runs before the block's marks update, so the market's
    /// mark starts again from the new book.
    fn maybe_market_relist(&mut self, height: u64) {
        let (Some(at), Some((market, scale))) = (self.mark_price_height, self.market_relist) else {
            return;
        };
        if height != at {
            return;
        }
        match self.orders.state.relist_market(
            crate::mersennet_orders::MarketId(market),
            scale,
            height,
        ) {
            Ok((cancelled, closed)) => tracing::warn!(
                height,
                market,
                scale,
                cancelled,
                closed,
                "market relisted: orders cancelled, positions closed at the last trade, new price scale"
            ),
            Err(e) => tracing::warn!(height, market, scale, %e, "market relist skipped"),
        }
    }

    fn maybe_price_rescale(&mut self, height: u64) {
        if self.price_scale_height == 0 || height != self.price_scale_height {
            return;
        }
        for (market, scale) in self.price_rescales.clone() {
            match self
                .orders
                .state
                .rescale_market(crate::mersennet_orders::MarketId(market), scale)
            {
                Ok(()) => tracing::info!(height, market, scale, "market price scale switched"),
                Err(e) => tracing::warn!(height, market, scale, %e, "market price rescale skipped"),
            }
        }
    }

    /// Agent grants issued by `owner` (RPC view).
    pub fn mersennet_orders_agents_of(
        &self,
        owner: Address,
    ) -> Vec<(Address, crate::mersennet_orders::AgentGrant)> {
        self.orders.state.agents_of(owner)
    }

    pub fn mersennet_orders_set_margin_params(&mut self, initial_bps: u64, maintenance_bps: u64) {
        self.orders
            .state
            .set_margin_params(initial_bps, maintenance_bps);
        self.record_event(DomainEvent::MersennetOrders(
            MersennetOrdersEvent::MarginParamsUpdated {
                initial_bps,
                maintenance_bps,
            },
        ));
    }

    #[allow(dead_code)]
    pub fn mersennet_orders_deposit_collateral(&mut self, owner: Address, amount: U256) {
        self.orders.state.deposit_collateral(owner, amount);
        self.record_event(DomainEvent::MersennetOrders(
            MersennetOrdersEvent::CollateralDeposited { owner, amount },
        ));
    }

    /// The next nonce to assign a server-submitted CLOB transaction for
    /// `owner`: one past the highest of (account nonce, highest queued
    /// mempool nonce). Keeps rapid-fire order txs from colliding.
    pub fn next_clob_nonce(&mut self, owner: Address) -> u64 {
        let account_nonce = self.get_account_nonce(owner).unwrap_or(0);
        // Fill the lowest free nonce from the account nonce upward. If a
        // prior CLOB tx was dropped (mempool full / gossip loss), always
        // incrementing past the highest queued nonce would leave a
        // permanent gap at account_nonce that stalls every later tx (none
        // can become "ready"), which starved all but the first market.
        self.mempool.next_free_nonce(owner, account_nonce)
    }

    /// Route a CLOB operation through consensus: build an unsigned
    /// precompile-call transaction (to 0x…0100) and submit it to the
    /// mempool. It gossips to the leader, is included in a block, and
    /// executes via the precompile deterministically on every node.
    ///
    /// This replaces the direct-state-mutation `mersennet_orders_*` RPC
    /// path, which mutated only the receiving node's local state — under
    /// single-leader BFT the leader never saw it and the CLOB diverged.
    /// The caller must be funded for gas + collateral. `value` is always
    /// zero (the precompile is non-payable).
    pub fn submit_orders_call(
        &mut self,
        owner: Address,
        calldata: Vec<u8>,
        precompile_gas: u64,
    ) -> Result<B256, TxRejection> {
        let nonce = self.next_clob_nonce(owner);
        // The EVM charges intrinsic gas (21k + calldata) before the
        // precompile runs, so the tx gas limit must cover intrinsic +
        // the precompile's internal gas requirement + headroom, or the
        // precompile OOGs and the order silently reverts.
        let gas_limit =
            21_000 + calldata.len() as u64 * 16 + precompile_gas.saturating_mul(2) + 30_000;
        let tx = Transaction {
            from: owner,
            to: Some(crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE),
            value: U256::ZERO,
            data: revm::primitives::Bytes::from(calldata),
            gas_limit,
            gas_price: self.base_fee.max(U256::from(1)),
            nonce,
            chain_id: Some(self.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        };
        // Use the same hash the tx index/lookup will compute, so the
        // returned txHash resolves via eth_getTransactionByHash.
        let hash = crate::crypto::tx_signing_hash(&tx);
        self.submit_tx_unsigned(tx)?;
        Ok(hash)
    }

    #[allow(dead_code)]
    pub fn mersennet_orders_is_liquidatable(&self, owner: Address) -> bool {
        self.orders.state.is_liquidatable(owner)
    }

    #[allow(dead_code)]
    pub fn mersennet_orders_liquidate(&mut self, owner: Address) -> bool {
        let liquidated = self.orders.state.liquidate(owner);
        self.record_event(DomainEvent::MersennetOrders(
            MersennetOrdersEvent::Liquidation { owner, liquidated },
        ));
        liquidated
    }

    pub fn mersennet_orders_order_book(&self, market: MarketId) -> Option<OrderBookView> {
        self.orders.state.order_book(market)
    }

    pub fn mersennet_orders_open_orders(&self, owner: Address) -> Vec<Order> {
        self.orders.state.open_orders(owner)
    }

    #[allow(dead_code)]
    pub fn bridge_enqueue_orders_to_evm(&mut self, payload: Bytes) -> BridgeMessage {
        let msg = self.bridge.orders_to_evm.push(
            BridgeDomain::MersennetOrders,
            BridgeDomain::MersennetEvm,
            payload,
        );
        self.record_event(DomainEvent::Bridge(BridgeEvent::Enqueued {
            queue: BridgeQueueKind::OrdersToEvm,
            message: msg.clone(),
        }));
        msg
    }

    #[allow(dead_code)]
    pub fn bridge_enqueue_evm_to_orders(&mut self, payload: Bytes) -> BridgeMessage {
        let msg = self.bridge.evm_to_orders.push(
            BridgeDomain::MersennetEvm,
            BridgeDomain::MersennetOrders,
            payload,
        );
        self.record_event(DomainEvent::Bridge(BridgeEvent::Enqueued {
            queue: BridgeQueueKind::EvmToOrders,
            message: msg.clone(),
        }));
        msg
    }

    #[allow(dead_code)]
    pub fn bridge_dequeue_orders_to_evm(&mut self) -> Option<BridgeMessage> {
        let msg = self.bridge.orders_to_evm.pop();
        if let Some(msg) = &msg {
            self.record_event(DomainEvent::Bridge(BridgeEvent::Dequeued {
                queue: BridgeQueueKind::OrdersToEvm,
                message: msg.clone(),
            }));
        }
        msg
    }

    #[allow(dead_code)]
    pub fn bridge_dequeue_evm_to_orders(&mut self) -> Option<BridgeMessage> {
        let msg = self.bridge.evm_to_orders.pop();
        if let Some(msg) = &msg {
            self.record_event(DomainEvent::Bridge(BridgeEvent::Dequeued {
                queue: BridgeQueueKind::EvmToOrders,
                message: msg.clone(),
            }));
        }
        msg
    }

    pub fn add_validator(&mut self, address: Address, stake: U256) -> Result<()> {
        // Every consensus validator gets a delegation pool so third parties
        // can stake to it via the 0x…0400 precompile.
        self.orders.state.staking.ensure_pool(address);
        self.consensus.stake(address, stake)
    }

    /// Register a non-native collateral asset (genesis / admin path).
    pub fn register_collateral_asset(
        &mut self,
        token: Address,
        weight_bps: u64,
        value_num: U256,
        value_den: U256,
        balances_slot: U256,
    ) {
        self.orders.state.register_collateral_asset(
            token,
            crate::mersennet_orders::CollateralAsset {
                weight_bps,
                value_num,
                value_den,
                balances_slot,
            },
        );
    }

    pub fn stake_validator(&mut self, address: Address, amount: U256) -> Result<()> {
        self.consensus.queue_stake(address, amount);
        Ok(())
    }

    pub fn unbond_validator(&mut self, address: Address, amount: U256) -> Result<()> {
        self.consensus.queue_unbond(address, amount);
        Ok(())
    }

    pub fn slash_validator(
        &mut self,
        address: Address,
        amount: U256,
        reason: impl Into<String>,
    ) -> Result<()> {
        self.consensus.queue_slash(address, amount, reason);
        Ok(())
    }

    pub fn fund_account(&mut self, address: Address, balance: U256, nonce: u64) {
        self.evm.state.mark_dirty(address);
        let code = Bytecode::new();
        let code_hash = KECCAK_EMPTY;
        let info = AccountInfo::new(balance, nonce, code_hash, code);
        self.evm.db.insert_account_info(address, info);
    }

    pub fn submit_tx(&mut self, tx: Transaction) -> Result<(), TxRejection> {
        self.validate_tx_basic(&tx)?;
        self.insert_validated_tx(tx)
    }

    /// Submit a transaction from eth_sendTransaction (unsigned, from field is trusted).
    /// Skips signature verification since the caller specifies `from` directly.
    pub fn submit_tx_unsigned(&mut self, tx: Transaction) -> Result<(), TxRejection> {
        self.validate_tx_basic_no_sig(&tx)?;
        self.insert_validated_tx(tx)
    }

    fn insert_validated_tx(&mut self, tx: Transaction) -> Result<(), TxRejection> {
        let account = self
            .evm
            .db
            .basic(tx.from)
            .map_err(|_| TxRejection::DatabaseError)?
            .unwrap_or_default();

        // Under the consensus floor a transaction can never become
        // includable (the base fee will not drop below it), so refuse it now
        // instead of parking it in the queued tier forever.
        let floor = self.base_fee_floor_at(self.block_number);
        if !floor.is_zero() && tx.gas_price < floor {
            metrics::increment_counter!("tx_rejected_under_fee_floor_total");
            return Err(TxRejection::GasPriceTooLow);
        }
        match self
            .mempool
            .validate(&tx, self.base_fee, account.nonce, account.balance)
        {
            Ok(()) => {}
            Err(TxRejection::FutureNonce) => {}
            // Above the floor but under today's base fee: queued until the
            // base fee comes down (EIP-1559 semantics), as before.
            Err(TxRejection::GasPriceTooLow) => {}
            Err(e) => return Err(e),
        }

        self.mempool.insert(tx, self.base_fee, account.nonce)?;
        metrics::increment_counter!("tx_submitted_total");
        Ok(())
    }

    pub fn execute_block(&mut self) -> Result<Block> {
        // Never produce for a height the network has already finalized.
        // Votes (tiny UDP packets) routinely arrive before the block they
        // vote for (large): on Sep 13 validator 3 reached the 2/3 quorum for
        // validator 4's block while still waiting for the block itself, then
        // its round timer fired and it produced a competing block — a
        // self-fork that finality could no longer undo because the height
        // was already marked finalized. Block-sync fetches the canonical
        // block within seconds; producing here can only create an orphan.
        if let Some(finalized) = self.finalized_hash(self.block_number) {
            metrics::increment_counter!("mersennet_produce_skipped_finalized_total");
            anyhow::bail!(
                "height {} is already finalized by the network ({finalized}); not producing a competing block",
                self.block_number
            );
        }
        self.checkpoint_before(self.block_number);
        self.maybe_epoch_transition(self.block_number);
        self.maybe_price_rescale(self.block_number);
        self.maybe_market_repair(self.block_number);
        self.maybe_rejoin(self.block_number);
        self.maybe_free_token_off(self.block_number);
        self.maybe_market_relist(self.block_number);
        self.maybe_settlement_switch(self.block_number);
        // Fee floor: from the switch the base fee never sits below the floor
        // (covers the switch block itself and a restart from a checkpoint).
        self.base_fee = self.base_fee.max(self.base_fee_floor_at(self.block_number));
        if let Some(me) = self.local_validator {
            self.record_leader_slots(self.block_number, me);
        }
        // Mainnet safety checks
        if let Err(e) = self.mainnet_guard.pre_block_checks(self.block_number) {
            return Err(anyhow::anyhow!("mainnet guard: {}", e));
        }

        // Auto-flip the privacy hard-fork switch if the scheduled
        // activation height has been reached. This must happen
        // *before* any tx is processed so the dispatch tables are
        // consistent for the whole block.
        let _flipped = self.auto_activate_privacy_if_scheduled();

        // DKG epoch boundary hook. Returns Some(new_epoch) iff a
        // new ceremony just started; in that case the consensus
        // layer will include DKG inputs in this block's HotStuff-2
        // sub-round.
        if self.privacy_mode_activated
            && let Some(new_epoch) = self.dkg.on_block(self.block_number)
        {
            metrics::counter!(
                "mersennet_dkg_ceremonies_started_total",
                1,
                "epoch" => new_epoch.to_string()
            );
            tracing::info!(
                block = self.block_number,
                epoch = new_epoch,
                "DKG ceremony started for new epoch"
            );
        }

        let start = Instant::now();
        let mut gas_used = 0u64;
        let mut receipts = Vec::new();
        let mut transactions = Vec::new();
        // Total supply before any state mutation in this block. The
        // full ledger is mirrored in memory, so this is exact and lets
        // the conservation invariant compare the block's net balance
        // delta against (minted - gas burned).
        let supply_before = self.sum_all_balances();
        let pre_shielded_snapshot = self.shielded_evm.state.snapshot();
        let pre_transparent_balances = self.shielded_evm.transparent_balances.clone();
        let pre_tick_witness = crate::state_proof::shielded_tick_witness(
            &self.shielded_orders,
            &self.threshold_mempool,
            &self.liquidation_auction,
        );
        let mut nonce_cache: HashMap<Address, u64> = HashMap::new();
        let mut progressed = true;

        #[cfg(test)]
        let _ctx_serial = precompile_test_lock();
        self.orders.state.current_height = self.block_number;
        self.orders.state.safety_height = self.signed_tx_height;
        self.orders.state.mark_height = self.mark_price_height;
        let epoch = self.orders.state.staking.epoch_of(self.block_number);
        self.orders.state.update_marks(epoch);
        let orders_state = std::mem::take(&mut self.orders.state);
        let shared_orders = Arc::new(Mutex::new(orders_state));
        precompiles::set_mersennet_orders_context(shared_orders.clone());
        precompiles::set_transparent_mersennet_orders_enabled(!self.privacy_mode_activated);
        // Capture CLOB events (fills/cancels/deposits) emitted by precompile
        // txs during this block so they land in block.domain_events.
        precompiles::set_orders_event_recording(true);

        // Generate market maker quotes and submit to orders engine
        let mm_markets: Vec<u64> = {
            let orders = shared_orders.lock().unwrap();
            orders.markets.values().map(|m| m.id.0).collect()
        };
        for market_id in &mm_markets {
            let quotes = self.market_maker.generate_quotes(*market_id);
            for quote in quotes {
                let mut orders = shared_orders.lock().unwrap();
                for (price, _size) in &quote.bids {
                    let _ = orders.place_order(
                        quote.owner,
                        crate::mersennet_orders::MarketId(*market_id),
                        crate::mersennet_orders::Side::Buy,
                        U256::from(*price),
                        U256::from(1),
                        crate::mersennet_orders::TimeInForce::Ioc,
                    );
                }
                for (price, _size) in &quote.asks {
                    let _ = orders.place_order(
                        quote.owner,
                        crate::mersennet_orders::MarketId(*market_id),
                        crate::mersennet_orders::Side::Sell,
                        U256::from(*price),
                        U256::from(1),
                        crate::mersennet_orders::TimeInForce::Ioc,
                    );
                }
            }
        }

        // Process expired intents
        self.intent_engine.expire_intents(self.block_number);

        // Execute ready intents
        let pending_intent_ids: Vec<B256> = self
            .intent_engine
            .pending_intents()
            .iter()
            .map(|i| i.id)
            .collect();
        for intent_id in pending_intent_ids {
            let _ = self
                .intent_engine
                .execute_intent(intent_id, self.block_number);
        }

        // Process Account Abstraction bundles
        if let Some(bundle) = self.aa_bundler.create_bundle(self.coinbase) {
            tracing::debug!(
                ops = bundle.ops.len(),
                gas = bundle.total_gas,
                "processing AA bundle"
            );
        }

        // CRITICAL: no early return (`?`) inside this loop — orders.state is
        // taken (left at Default) until the restore below, so bailing out
        // mid-loop would wipe the entire CLOB (markets, books, collateral)
        // and the next commit would persist the empty state. A tx that fails
        // validation is dropped from the mempool and skipped instead.
        while progressed {
            progressed = false;
            let mut senders = self.mempool.senders();
            senders.sort_by(|a, b| {
                let a_nonce = nonce_cache
                    .get(a)
                    .copied()
                    .unwrap_or_else(|| self.get_account_nonce(*a).unwrap_or_default());
                let b_nonce = nonce_cache
                    .get(b)
                    .copied()
                    .unwrap_or_else(|| self.get_account_nonce(*b).unwrap_or_default());
                let a_fee = self.mempool.ready_fee(*a, a_nonce).unwrap_or_default();
                let b_fee = self.mempool.ready_fee(*b, b_nonce).unwrap_or_default();
                b_fee.cmp(&a_fee)
            });

            for sender in senders {
                let expected_nonce = match nonce_cache.entry(sender) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let Ok(nonce) = self.get_account_nonce(sender) else {
                            continue;
                        };
                        *entry.insert(nonce)
                    }
                };

                let Some(tx_gas) = self.mempool.ready_gas(sender, expected_nonce) else {
                    continue;
                };

                if gas_used.saturating_add(tx_gas) > self.gas_limit_per_block {
                    continue;
                }

                let Some(tx) = self.mempool.take_ready(sender, expected_nonce) else {
                    continue;
                };
                if self.signed_txs_at(self.block_number) && !self.tx_proves_sender(&tx) {
                    tracing::warn!(
                        from = %tx.from,
                        nonce = tx.nonce,
                        "dropping mempool tx that does not prove its sender"
                    );
                    progressed = true;
                    continue;
                }

                let execution = if tx.tx_type == crate::shielded_evm::SHIELDED_TX_TYPE {
                    self.apply_shielded_tx(&tx)
                } else {
                    match self.execute_tx(&tx) {
                        Ok(exec) => exec,
                        Err(e) => {
                            // Invalid tx (bad nonce, EIP-3607, …): drop it and
                            // move on — never abort the block mid-production.
                            tracing::warn!(
                                from = %tx.from,
                                nonce = tx.nonce,
                                error = %e,
                                "dropping invalid mempool tx during block production"
                            );
                            progressed = true;
                            continue;
                        }
                    }
                };
                gas_used = gas_used.saturating_add(execution.gas_used);
                if let Some(nonce) = nonce_cache.get_mut(&tx.from) {
                    *nonce = nonce.saturating_add(1);
                }
                receipts.push(Receipt {
                    success: execution.success,
                    gas_used: execution.gas_used,
                    output: execution.output.clone(),
                    created_address: execution.created_address,
                    error: None,
                    logs: execution.logs.clone(),
                });
                transactions.push(tx);
                progressed = true;
            }
        }

        precompiles::clear_mersennet_orders_context();
        precompiles::set_transparent_mersennet_orders_enabled(true);
        self.pending_events
            .extend(precompiles::drain_orders_events());
        precompiles::set_orders_event_recording(false);
        self.orders.state = Arc::try_unwrap(shared_orders)
            .expect("no other Arc references")
            .into_inner()
            .expect("mutex not poisoned");

        // Good-till-date sweep: drop resting orders whose expiry height has
        // passed. Runs at the same point (post-tx, pre-commit) on producers
        // and importers, so every node cancels the same orders per block.
        let _ = self.orders.state.expire_orders(self.block_number);

        // Privacy-redesign Phase 4 — discrete-time auction + sealed-
        // bid liquidation tick. No-op pre-fork.
        if self.privacy_mode_activated {
            self.run_shielded_tick();
        }

        for tx in &transactions {
            self.mempool.remove_mined(tx.from, tx.nonce);
        }

        // Preliminary header-only hash: a stable label for the
        // (simulated) NetworkSim finality rounds + reward computation.
        // The canonical, content-committing block hash is derived below
        // once the state root is known, then stamped back in.
        let prelim_hash = B256::from(mersennet_zkp::sp1::derive_block_hash(
            self.block_number,
            &self.header_witness(
                gas_used,
                transactions.len() as u64,
                B256::ZERO,
                0,
                B256::ZERO,
                B256::ZERO,
                B256::ZERO,
            ),
        ));
        let applied_validator_changes = self.consensus.apply_pending_changes(self.block_number);
        let (finality_rounds, slashing_evidence) =
            self.consensus
                .run_finality_rounds(prelim_hash, self.block_number, 2);
        for evidence in &slashing_evidence {
            let amount = self
                .consensus
                .slash_amount_for_evidence(evidence, self.block_number);
            if amount.is_zero() {
                continue;
            }
            let reason = match evidence.kind {
                EvidenceKind::DoubleSign => "double_sign_evidence",
                EvidenceKind::PrecommitTimeout => "precommit_timeout",
            };
            self.consensus
                .queue_slash(evidence.validator, amount, reason);
            self.consensus.record_offense(evidence.validator);
        }
        let mut consensus = self.consensus.finalize(prelim_hash, self.block_number);
        // `finalize` names the winner of a weighted priority lottery, not the
        // leader the rotation elected — the node stamps its own address on
        // the block after production. Use that address for everything this
        // block credits, or the proposer's fee share lands on another account
        // on this node only and its state parts from every importer's.
        if let Some(me) = self.local_validator {
            consensus.proposer = me;
        }
        let finalized = finality_rounds.iter().any(|round| round.finalized);
        consensus.finalized = finalized;
        let unbonded = self.consensus.process_unbonding(self.block_number);
        let slashes = self.consensus.apply_pending_slashes(self.block_number);
        let rewards = consensus.rewards.clone();
        let total_reward = consensus.total_reward;
        let burned_reward = consensus.burned_reward;

        self.apply_rewards(&rewards)?;
        self.apply_fee_split(
            self.block_number,
            self.base_fee,
            gas_used,
            consensus.proposer,
        );

        self.evm.state.begin_commit(self.block_number)?;
        let state_root = self.evm.state.commit_state(
            &self.evm.db,
            &self.orders.state,
            &self.bridge.orders_to_evm,
            &self.bridge.evm_to_orders,
            self.block_number,
        )?;

        // Update flat state with committed changes
        {
            let mut account_changes = Vec::new();
            for (addr, info) in self.evm.db.accounts.iter() {
                account_changes.push((
                    *addr,
                    FlatAccount {
                        balance: info.info.balance,
                        nonce: info.info.nonce,
                        code_hash: info.info.code_hash,
                        storage_root: B256::ZERO,
                    },
                ));
            }
            let changeset = StateChangeset {
                account_changes,
                storage_changes: Vec::new(),
                code_changes: Vec::new(),
            };
            let _ = self
                .flat_state
                .commit_block(self.block_number, state_root, changeset);
        }

        let mut bridge_orders_to_evm = Vec::new();
        let mut bridge_evm_to_orders = Vec::new();
        while let Some(msg) = self.bridge.orders_to_evm.pop() {
            bridge_orders_to_evm.push(msg);
        }
        while let Some(msg) = self.bridge.evm_to_orders.pop() {
            bridge_evm_to_orders.push(msg);
        }

        let domain_events = std::mem::take(&mut self.pending_events);

        let tx_count = transactions.len();
        // A clock behind the chain stamps the parent's time, never earlier.
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(test_clock_skew_secs())
            .max(self.chain.last().map_or(0, |b| b.timestamp));

        // Canonical, content-committing block hash: binds the parent
        // hash (hash-linked chain), timestamp, transaction root, state
        // root, and receipts root. Computed here, after the state root
        // is known, so the hash actually commits to the block's content.
        let parent_hash = self.chain.last().map(|b| b.hash).unwrap_or(B256::ZERO);
        let tx_root = Self::compute_tx_root(&transactions, self.signed_txs_at(self.block_number));
        let receipts_root = Self::compute_receipts_root(&receipts);
        let header_witness = self.header_witness(
            gas_used,
            transactions.len() as u64,
            parent_hash,
            timestamp,
            tx_root,
            state_root,
            receipts_root,
        );
        let hash = B256::from(mersennet_zkp::sp1::derive_block_hash(
            self.block_number,
            &header_witness,
        ));
        // Stamp the canonical hash into the consensus record.
        consensus.block_hash = hash;

        // Privacy-redesign Phase 4 — compute shielded roots + the SP1
        // state-transition proof. Pre-fork the roots stay
        // `B256::ZERO` and no proof is generated. The proof binds to the
        // canonical content hash.
        let (shielded_state_root, nullifier_root, shielded_event_root, state_proof) = self
            .shielded_block_header(
                &transactions,
                &header_witness,
                gas_used,
                Some(&pre_shielded_snapshot),
                Some(&pre_transparent_balances),
                Some(&pre_tick_witness),
            )?;

        let block = Block {
            number: self.block_number,
            chain_id: self.chain_id,
            timestamp,
            gas_limit: self.gas_limit_per_block,
            gas_used,
            base_fee: self.base_fee,
            coinbase: consensus.proposer,
            hash,
            parent_hash,
            proposer: consensus.proposer,
            finalized: consensus.finalized,
            consensus,
            unbonded,
            applied_validator_changes,
            slashes,
            finality_rounds,
            slashing_evidence,
            rewards,
            total_reward,
            burned_reward,
            state_root,
            transactions,
            receipts,
            bridge_orders_to_evm,
            bridge_evm_to_orders,
            domain_events,
            shielded_state_root,
            nullifier_root,
            shielded_event_root,
            state_proof,
            proposer_sig: None,
            // The producer stores the receipts it hashed.
            producer_receipts_root: None,
        };

        self.chain.push(block.clone());
        self.trim_chain_window();
        self.evm.state.store_block(&block)?;
        self.evm.state.end_commit()?;
        self.last_block_applied_at = Some(std::time::Instant::now());

        // Privacy-redesign Phase 4 — persist shielded state at end of
        // block. No-op pre-fork (the subsystems are still in their
        // initial state and saving an empty snapshot is harmless).
        if self.privacy_mode_activated
            && let Some(p) = &self.shielded_persistence
            && let Err(e) = p.save_shielded_evm(&self.shielded_evm, block.number)
        {
            tracing::warn!(error = ?e, block = block.number, "shielded persistence save failed");
        }

        // Run formal verification invariant checks.
        //
        // Conservation of value: the only source of newly minted value
        // is the block reward (`total_reward`, credited to validators by
        // `apply_rewards`); the only burn is the base fee, which revm
        // removes from senders without crediting the coinbase
        // (`base_fee * gas_used`). Transfers and priority tips conserve
        // value. `burned_reward` is scheduled-but-undistributed dust
        // that is never minted, so it must NOT appear here. We encode
        // the pre/post total supply as single-entry maps because the
        // checker compares the sums.
        {
            use crate::formal_verification::BlockReport;
            let supply_after = self.sum_all_balances();
            // The treasury/proposer shares of the base fee are re-minted by
            // `apply_fee_split`; only the remainder leaves the supply.
            let gas_burned = self.fee_split(self.block_number, self.base_fee, gas_used).2;
            let report = BlockReport {
                height: block.number,
                balances_before: HashMap::from([(Address::ZERO, supply_before)]),
                balances_after: HashMap::from([(Address::ZERO, supply_after)]),
                minted: block.total_reward,
                burned: gas_burned,
                fills: Vec::new(),
                best_bid: 0,
                best_ask: u64::MAX,
                nonces: HashMap::new(),
                fill_prices: Vec::new(),
            };
            let violations = self.invariant_checker.check_all(block.number, &report);
            if !violations.is_empty() {
                for v in &violations {
                    tracing::warn!(
                        invariant = ?v.invariant,
                        severity = ?v.severity,
                        desc = %v.description,
                        "invariant violation detected"
                    );
                }
            }
        }

        metrics::increment_counter!("mersennet_blocks_produced_total");
        metrics::gauge!("mersennet_height", self.block_number as f64);
        metrics::gauge!("mersennet_block_gas_used", gas_used as f64);
        metrics::gauge!("mersennet_block_tx_count", tx_count as f64);
        tracing::info!(
            height = self.block_number,
            txs = tx_count,
            gas = gas_used,
            finalized,
            base_fee = %self.base_fee,
            "block produced"
        );

        self.base_fee = self.next_base_fee(gas_used);
        self.mempool.promote(self.base_fee);
        self.mempool.demote(self.base_fee);
        metrics::gauge!("mersennet_base_fee_wei", self.base_fee.as_limbs()[0] as f64);

        self.block_number += 1;
        metrics::histogram!(
            "mersennet_block_execution_seconds",
            start.elapsed().as_secs_f64()
        );

        // Post-block mainnet checks
        if let Err(e) = self.mainnet_guard.post_block_checks(
            self.block_number.saturating_sub(1),
            block.gas_used,
            block.transactions.len(),
        ) {
            tracing::warn!(%e, "mainnet post-block check warning");
        }

        Ok(block)
    }

    /// Execute a block using parallel EVM execution (Block-STM / Grevm pattern).
    ///
    /// Collects transactions from the mempool identically to `execute_block`, then
    /// delegates execution to `ParallelExecutor` which groups independent txs and
    /// runs them concurrently on forked DB snapshots. Falls back to sequential if
    /// the batch is small or conflicts are detected.
    pub fn execute_block_parallel(&mut self) -> Result<Block> {
        let start = Instant::now();
        self.base_fee = self.base_fee.max(self.base_fee_floor_at(self.block_number));

        // Phase 1: Collect transactions from mempool (same priority logic as execute_block)
        let mut estimated_gas = 0u64;
        let mut collected_txs: Vec<Transaction> = Vec::new();
        let mut nonce_cache: HashMap<Address, u64> = HashMap::new();
        let mut progressed = true;

        while progressed {
            progressed = false;
            let mut senders = self.mempool.senders();
            senders.sort_by(|a, b| {
                let a_nonce = nonce_cache
                    .get(a)
                    .copied()
                    .unwrap_or_else(|| self.get_account_nonce(*a).unwrap_or_default());
                let b_nonce = nonce_cache
                    .get(b)
                    .copied()
                    .unwrap_or_else(|| self.get_account_nonce(*b).unwrap_or_default());
                let a_fee = self.mempool.ready_fee(*a, a_nonce).unwrap_or_default();
                let b_fee = self.mempool.ready_fee(*b, b_nonce).unwrap_or_default();
                b_fee.cmp(&a_fee)
            });

            for sender in senders {
                let expected_nonce = match nonce_cache.entry(sender) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let nonce = self.get_account_nonce(sender)?;
                        *entry.insert(nonce)
                    }
                };

                let Some(tx_gas) = self.mempool.ready_gas(sender, expected_nonce) else {
                    continue;
                };

                if estimated_gas.saturating_add(tx_gas) > self.gas_limit_per_block {
                    continue;
                }

                let Some(tx) = self.mempool.take_ready(sender, expected_nonce) else {
                    continue;
                };
                if self.signed_txs_at(self.block_number) && !self.tx_proves_sender(&tx) {
                    progressed = true;
                    continue;
                }

                estimated_gas = estimated_gas.saturating_add(tx_gas);
                if let Some(nonce) = nonce_cache.get_mut(&tx.from) {
                    *nonce = nonce.saturating_add(1);
                }
                collected_txs.push(tx);
                progressed = true;
            }
        }

        // Phase 2a: Split shielded txs out — they don't traverse the
        // EVM, so they can't go through ParallelExecutor. They mutate
        // dedicated subsystems (shielded_evm, shielded_orders,
        // liquidation_auction) and are applied sequentially below.
        let pre_shielded_snapshot = self.shielded_evm.state.snapshot();
        let pre_transparent_balances = self.shielded_evm.transparent_balances.clone();
        let pre_tick_witness = crate::state_proof::shielded_tick_witness(
            &self.shielded_orders,
            &self.threshold_mempool,
            &self.liquidation_auction,
        );

        let (evm_txs, shielded_txs): (Vec<Transaction>, Vec<Transaction>) = collected_txs
            .iter()
            .cloned()
            .partition(|t| t.tx_type != crate::shielded_evm::SHIELDED_TX_TYPE);

        // Phase 2b: Execute non-shielded txs via ParallelExecutor.
        let num_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let executor = ParallelExecutor::new(num_threads, 3);
        let par_result = executor.execute(
            &evm_txs,
            &self.evm.db,
            self.chain_id,
            self.block_number,
            self.coinbase,
            self.gas_limit_per_block,
            self.base_fee,
            self.spec_id,
        );

        // Phase 3: Apply execution results
        self.evm.db = par_result.merged_db;
        for addr in &par_result.dirty_addresses {
            self.evm.state.mark_dirty(*addr);
        }

        let mut gas_used = 0u64;
        let mut receipts = Vec::new();
        let mut transactions = Vec::new();

        for (idx, exec) in par_result.results {
            gas_used = gas_used.saturating_add(exec.gas_used);
            if let Some(addr) = exec.created_address {
                self.code_publication_registry
                    .record_deployment(addr, evm_txs[idx].from);
            }
            receipts.push(Receipt {
                success: exec.success,
                gas_used: exec.gas_used,
                output: exec.output.clone(),
                created_address: exec.created_address,
                error: None,
                logs: exec.logs.clone(),
            });
            transactions.push(evm_txs[idx].clone());
        }

        // Phase 3b: Sequentially apply shielded txs to the privacy
        // subsystems. They never touch revm state, so applying them
        // after the parallel phase preserves determinism.
        for tx in shielded_txs {
            let execution = self.apply_shielded_tx(&tx);
            gas_used = gas_used.saturating_add(execution.gas_used);
            receipts.push(Receipt {
                success: execution.success,
                gas_used: execution.gas_used,
                output: execution.output.clone(),
                created_address: execution.created_address,
                error: None,
                logs: execution.logs.clone(),
            });
            transactions.push(tx);
        }

        // Phase 3c: Shielded tick (FBA + liquidation auctions).
        if self.privacy_mode_activated {
            self.run_shielded_tick();
        }

        for tx in &transactions {
            self.mempool.remove_mined(tx.from, tx.nonce);
        }

        // Phase 4: Consensus and finalization (identical to execute_block)
        // Preliminary header-only hash: a stable label for the
        // (simulated) NetworkSim finality rounds + reward computation.
        // The canonical, content-committing block hash is derived below
        // once the state root is known, then stamped back in.
        let prelim_hash = B256::from(mersennet_zkp::sp1::derive_block_hash(
            self.block_number,
            &self.header_witness(
                gas_used,
                transactions.len() as u64,
                B256::ZERO,
                0,
                B256::ZERO,
                B256::ZERO,
                B256::ZERO,
            ),
        ));
        let applied_validator_changes = self.consensus.apply_pending_changes(self.block_number);
        let (finality_rounds, slashing_evidence) =
            self.consensus
                .run_finality_rounds(prelim_hash, self.block_number, 2);
        for evidence in &slashing_evidence {
            let amount = self
                .consensus
                .slash_amount_for_evidence(evidence, self.block_number);
            if amount.is_zero() {
                continue;
            }
            let reason = match evidence.kind {
                EvidenceKind::DoubleSign => "double_sign_evidence",
                EvidenceKind::PrecommitTimeout => "precommit_timeout",
            };
            self.consensus
                .queue_slash(evidence.validator, amount, reason);
            self.consensus.record_offense(evidence.validator);
        }
        let mut consensus = self.consensus.finalize(prelim_hash, self.block_number);
        // `finalize` names the winner of a weighted priority lottery, not the
        // leader the rotation elected — the node stamps its own address on
        // the block after production. Use that address for everything this
        // block credits, or the proposer's fee share lands on another account
        // on this node only and its state parts from every importer's.
        if let Some(me) = self.local_validator {
            consensus.proposer = me;
        }
        let finalized = finality_rounds.iter().any(|round| round.finalized);
        consensus.finalized = finalized;
        let unbonded = self.consensus.process_unbonding(self.block_number);
        let slashes = self.consensus.apply_pending_slashes(self.block_number);
        let rewards = consensus.rewards.clone();
        let total_reward = consensus.total_reward;
        let burned_reward = consensus.burned_reward;

        self.apply_rewards(&rewards)?;
        self.apply_fee_split(
            self.block_number,
            self.base_fee,
            gas_used,
            consensus.proposer,
        );

        self.evm.state.begin_commit(self.block_number)?;
        let state_root = self.evm.state.commit_state(
            &self.evm.db,
            &self.orders.state,
            &self.bridge.orders_to_evm,
            &self.bridge.evm_to_orders,
            self.block_number,
        )?;

        let mut bridge_orders_to_evm = Vec::new();
        let mut bridge_evm_to_orders = Vec::new();
        while let Some(msg) = self.bridge.orders_to_evm.pop() {
            bridge_orders_to_evm.push(msg);
        }
        while let Some(msg) = self.bridge.evm_to_orders.pop() {
            bridge_evm_to_orders.push(msg);
        }

        let domain_events = std::mem::take(&mut self.pending_events);

        let tx_count = transactions.len();
        // A clock behind the chain stamps the parent's time, never earlier.
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(test_clock_skew_secs())
            .max(self.chain.last().map_or(0, |b| b.timestamp));

        let parent_hash = self.chain.last().map(|b| b.hash).unwrap_or(B256::ZERO);
        let tx_root = Self::compute_tx_root(&transactions, self.signed_txs_at(self.block_number));
        let receipts_root = Self::compute_receipts_root(&receipts);
        let header_witness = self.header_witness(
            gas_used,
            transactions.len() as u64,
            parent_hash,
            timestamp,
            tx_root,
            state_root,
            receipts_root,
        );
        let hash = B256::from(mersennet_zkp::sp1::derive_block_hash(
            self.block_number,
            &header_witness,
        ));
        consensus.block_hash = hash;

        let (shielded_state_root, nullifier_root, shielded_event_root, state_proof) = self
            .shielded_block_header(
                &transactions,
                &header_witness,
                gas_used,
                Some(&pre_shielded_snapshot),
                Some(&pre_transparent_balances),
                Some(&pre_tick_witness),
            )?;

        let block = Block {
            number: self.block_number,
            chain_id: self.chain_id,
            timestamp,
            gas_limit: self.gas_limit_per_block,
            gas_used,
            base_fee: self.base_fee,
            coinbase: consensus.proposer,
            hash,
            parent_hash,
            proposer: consensus.proposer,
            finalized: consensus.finalized,
            consensus,
            unbonded,
            applied_validator_changes,
            slashes,
            finality_rounds,
            slashing_evidence,
            rewards,
            total_reward,
            burned_reward,
            state_root,
            transactions,
            receipts,
            bridge_orders_to_evm,
            bridge_evm_to_orders,
            domain_events,
            shielded_state_root,
            nullifier_root,
            shielded_event_root,
            state_proof,
            proposer_sig: None,
            // The producer stores the receipts it hashed.
            producer_receipts_root: None,
        };

        self.chain.push(block.clone());
        self.trim_chain_window();
        self.evm.state.store_block(&block)?;
        self.evm.state.end_commit()?;
        self.last_block_applied_at = Some(std::time::Instant::now());

        // Privacy-redesign Phase 4 — persist shielded state.
        if self.privacy_mode_activated
            && let Some(p) = &self.shielded_persistence
            && let Err(e) = p.save_shielded_evm(&self.shielded_evm, block.number)
        {
            tracing::warn!(error = ?e, block = block.number, "shielded persistence save failed (parallel)");
        }

        metrics::increment_counter!("mersennet_blocks_produced_total");
        metrics::gauge!("mersennet_height", self.block_number as f64);
        metrics::gauge!("mersennet_block_gas_used", gas_used as f64);
        metrics::gauge!("mersennet_block_tx_count", tx_count as f64);
        tracing::info!(
            height = self.block_number,
            txs = tx_count,
            gas = gas_used,
            finalized,
            base_fee = %self.base_fee,
            "block produced (parallel)"
        );

        self.base_fee = self.next_base_fee(gas_used);
        self.mempool.promote(self.base_fee);
        self.mempool.demote(self.base_fee);
        metrics::gauge!("mersennet_base_fee_wei", self.base_fee.as_limbs()[0] as f64);

        self.block_number += 1;
        metrics::histogram!(
            "mersennet_block_execution_seconds",
            start.elapsed().as_secs_f64()
        );
        Ok(block)
    }

    /// After a locally produced block is signed, stamp the proposer's address
    /// and signature onto the copy already stored in `self.chain` so peer
    /// sync (which reads from the chain) serves authenticated blocks — not
    /// the unsigned pre-signature snapshot.
    pub fn attach_proposer_sig(&mut self, height: u64, proposer: Address, sig: (U256, U256, u64)) {
        if let Some(block) = self.chain.iter_mut().rev().find(|b| b.number == height) {
            block.proposer = proposer;
            block.coinbase = proposer;
            block.consensus.proposer = proposer;
            block.proposer_sig = Some(sig);
            // Persist the SIGNED block. `execute_block` calls `store_block`
            // before the signature exists, so the on-disk copy is unsigned;
            // peers serve synced blocks from disk (`get_block`), and a
            // syncing node rejects unsigned blocks ("no proposer signature").
            // Re-store here so block-sync serves authenticated blocks —
            // without this a wiped/behind node can never catch up.
            let signed = block.clone();
            if let Err(e) = self.evm.state.store_block(&signed) {
                tracing::warn!(height, error = %e, "failed to persist signed block");
            }
        }
    }

    /// Ingest a gossiped block. Blocks are buffered and applied
    /// strictly in ascending-height order via `Engine::apply_imported_block`,
    /// which re-executes the block's transactions so non-producing
    /// nodes converge on the same state as the producer. Out-of-order
    /// or duplicate deliveries are tolerated.
    pub fn import_block(&mut self, block: Block) {
        // Track the network's head regardless of whether we can apply this
        // block, so a behind/wedged validator knows not to produce (see
        // `is_behind_network`). Only an authentic block of this chain moves
        // it (see `counts_toward_network_head`).
        if block.number > self.highest_observed_height && self.counts_toward_network_head(&block) {
            self.highest_observed_height = block.number;
        }
        // Already applied — with one exception. If the state is committed at
        // `block_number - 1` but the block record for that height is missing
        // (see the resume check in `new_with_backend`), this block IS the
        // missing head: it must chain onto the head we hold and commit to the
        // state root we have. Slot it in without executing (the state already
        // includes it), which un-wedges the node on the next sync round.
        if block.number + 1 == self.block_number && self.latest_height() + 1 == block.number {
            let parent_ok = self.chain.last().map(|b| b.hash).unwrap_or(B256::ZERO)
                == block.parent_hash
                || (self.chain.is_empty() && block.parent_hash == B256::ZERO);
            let committed_root = self.evm.state.compute_state_root();
            let root_ok = block.state_root == B256::ZERO || block.state_root == committed_root;
            if parent_ok && root_ok {
                if let Err(err) = self.evm.state.store_block(&block) {
                    tracing::error!(height = block.number, %err, "failed to store the missing head block");
                    return;
                }
                metrics::increment_counter!("mersennet_resume_head_block_filled_total");
                tracing::info!(
                    height = block.number,
                    block_hash = %block.hash,
                    "filled the missing head block record from a peer; resuming normal import"
                );
                self.chain.push(block);
                self.trim_chain_window();
                self.fork_detected_at = None;
            } else {
                tracing::error!(
                    height = block.number,
                    parent_ok,
                    root_ok,
                    committed_root = %committed_root,
                    block_root = %block.state_root,
                    "the block offered for the missing head does not match the committed state; re-run the installer with --reset-state"
                );
            }
            return;
        }
        // Already applied: if it is a *different* block for a recent height,
        // keep it — finality may pick it over ours (see reorg_to_finalized).
        if block.number < self.block_number {
            if block.number + ROLLBACK_WINDOW >= self.block_number
                && self
                    .block_by_number(block.number)
                    .map(|b| b.hash != block.hash)
                    .unwrap_or(false)
                && self
                    .finalized_hash(block.number)
                    .is_none_or(|f| f == block.hash)
            {
                self.remember_alt_block(block);
            }
            return;
        }
        // Too far ahead to buffer usefully — block sync will backfill
        // the gap. Bounds memory against a flood of future blocks.
        if block.number > self.block_number.saturating_add(512) {
            return;
        }
        // A proposal for a height the network has already finalized with a
        // different hash lost a leader-timeout race. Applying it would put
        // this node on a dead branch (there is no automatic reorg), which is
        // exactly how a node finishing its catch-up used to fork at the tip:
        // it had buffered every gossip proposal while syncing and applied
        // the orphaned one when block-sync reached that height.
        if let Some(finalized) = self.finalized_hash(block.number)
            && finalized != block.hash
        {
            metrics::increment_counter!("mersennet_import_orphan_dropped_total");
            tracing::warn!(
                height = block.number,
                block_hash = %block.hash,
                finalized_hash = %finalized,
                "dropping competing proposal for an already-finalized height"
            );
            return;
        }
        self.import_buffer.insert(block.number, block);

        // Drain consecutive buffered blocks starting at the next
        // expected height.
        while let Some(next) = self.import_buffer.remove(&self.block_number) {
            let height = next.number;
            // Finality may have arrived after this block was buffered.
            if let Some(finalized) = self.finalized_hash(height)
                && finalized != next.hash
            {
                metrics::increment_counter!("mersennet_import_orphan_dropped_total");
                tracing::warn!(
                    height,
                    block_hash = %next.hash,
                    finalized_hash = %finalized,
                    "dropping buffered competing proposal for an already-finalized height; waiting for the canonical block"
                );
                break;
            }
            // A finalized block that does not extend our head means our head is on
            // a dead branch: finality covers ancestors, so the block's parent is
            // canonical and our block at that height never will be. Roll back to
            // it through the checkpoints; block-sync (or a remembered competing
            // proposal) supplies the canonical parent, whose own parent is checked
            // the same way, one height per step. A lagging validator that built its
            // own blocks for heights the network had already filled stopped here
            // with FORK DETECTED until its operator reset it (30 Sep, 2,007,638–9).
            // Blocks arrive with the hash they claim and only that hash is
            // finalized, so the hash is re-derived before its parent is trusted.
            if height >= 2
                && self.finalized_hash(height) == Some(next.hash)
                && self
                    .chain
                    .last()
                    .is_some_and(|head| head.number + 1 == height && head.hash != next.parent_hash)
                && self.header_commits_to_hash(&next)
            {
                let parent_height = height - 1;
                let parent_hash = next.parent_hash;
                if self
                    .finalized_hash(parent_height)
                    .is_some_and(|f| f != parent_hash)
                {
                    tracing::error!(
                        height = parent_height,
                        %parent_hash,
                        "a finalized block's parent conflicts with the hash finalized at that height"
                    );
                    break;
                }
                // Finality covers every ancestor: follow the parents down
                // through the competing blocks we hold to where they join our
                // chain, and roll back there at once (one height per round
                // took minutes after a split, and could run out of
                // checkpoints on the way).
                let (target, target_hash, ancestors) =
                    self.finalized_ancestry(parent_height, parent_hash);
                // Joined: the lowest ancestor we hold attaches to our chain.
                // Otherwise this is one step down a branch we do not hold
                // whole, and may end below our checkpoints.
                let joined = ancestors.iter().any(|b| {
                    b.number == target
                        && target > 0
                        && self.block_by_number(target - 1).map(|x| x.hash) == Some(b.parent_hash)
                });
                tracing::warn!(
                    height,
                    block_hash = %next.hash,
                    %parent_hash,
                    rollback_to = target,
                    "a finalized block does not extend our head; rolling back to where its branch joins ours"
                );
                self.finalized_heights.insert(target, target_hash);
                for b in ancestors {
                    self.finalized_heights.insert(b.number, b.hash);
                    if b.number > target {
                        if let Some(alts) = self.alt_blocks.get_mut(&b.number) {
                            alts.retain(|a| a.hash != b.hash);
                        }
                        self.import_buffer.insert(b.number, b);
                    }
                }
                self.import_buffer.insert(height, next);
                if !self.reorg_to_finalized(target, target_hash) {
                    self.mark_unrecoverable();
                    break;
                }
                // A heal already asked for stands until we are back on the
                // finalized chain: a step that cannot reach the fork point
                // (below the window) must not reset it, or the node rolls
                // back and forth in its window and never heals.
                if joined {
                    self.unrecoverable_since = None;
                }
                continue;
            }
            // Only a block that does not extend our head can fail on its parent.
            let mut failed_block =
                (self.chain.last().map(|b| b.hash) != Some(next.parent_hash)).then(|| next.clone());
            if let Err(e) = self.apply_imported_block(next) {
                let msg = e.to_string();
                // A persistent parent-hash mismatch means this node is on a
                // minority fork and can no longer follow the canonical chain
                // (there is no automatic reorg yet — full fork-choice is the
                // remaining consensus item). Surface it loudly and via a metric
                // so monitoring can trigger an operator resync instead of the
                // node silently stalling.
                if msg.contains("parent hash mismatch") {
                    metrics::increment_counter!("mersennet_import_fork_detected_total");
                    self.fork_detected_at = Some(std::time::Instant::now());
                    // Keep it: it is the first block of the other branch above
                    // our head, which fork choice needs to see whole.
                    if let Some(failed) = failed_block.take() {
                        self.remember_alt_block(failed);
                    }
                    // Nothing finalized this block here: ask peers for the
                    // votes that did (the sync loop fetches the certificate;
                    // once applied, the next delivery takes the rollback above).
                    if self.finalized_hash(height).is_none() {
                        self.wanted_cert = Some(height);
                    }
                    tracing::error!(
                        height,
                        error = %msg,
                        "FORK DETECTED: local head diverges from canonical chain; node needs a state resync"
                    );
                } else {
                    tracing::warn!(height, error = %msg, "failed to apply imported block");
                }
                // Stop draining; the block will be re-gossiped and
                // retried. Do not loop on a persistently failing block.
                break;
            }
        }
    }

    /// Count what a stricter import would reject, without rejecting it:
    /// a block hash that does not re-derive from the block's contents, and
    /// transactions whose signature does not prove their sender. A wallet
    /// transaction can only be checked against its raw envelope, which this
    /// node has if the transaction reached its mempool.
    fn audit_imported_block(&self, block: &Block) {
        if !self.header_commits_to_hash(block) {
            metrics::increment_counter!("mersennet_import_audit_block_hash_mismatch_total");
            tracing::warn!(
                height = block.number,
                proposer = %block.proposer,
                "import audit: block hash does not re-derive from its contents"
            );
        }
        for tx in &block.transactions {
            let result = self.audit_tx_signature(tx);
            metrics::increment_counter!("mersennet_import_audit_tx_total", "result" => result);
            if matches!(result, "unsigned" | "envelope_mismatch") {
                tracing::warn!(
                    height = block.number,
                    proposer = %block.proposer,
                    tx = %tx.canonical_hash(),
                    from = %tx.from,
                    result,
                    "import audit: transaction does not prove its sender"
                );
            }
        }
    }

    fn audit_tx_signature(&self, tx: &Transaction) -> &'static str {
        let Some((r, s, v)) = tx.signature else {
            return "unsigned";
        };
        if let Some(raw) = self.raw_tx_cache.get(&tx.canonical_hash()) {
            return match crypto::decode_raw_signed_tx(raw) {
                Ok(signed)
                    if signed.tx.from == tx.from
                        && signed.tx.to == tx.to
                        && signed.tx.value == tx.value
                        && signed.tx.data == tx.data
                        && signed.tx.nonce == tx.nonce
                        && signed.tx.gas_limit == tx.gas_limit
                        && signed.tx.chain_id == tx.chain_id =>
                {
                    "envelope_ok"
                }
                _ => "envelope_mismatch",
            };
        }
        let signed = SignedTransaction {
            tx: tx.clone(),
            v: U256::from(v),
            r,
            s,
            tx_type: 0,
        };
        match crypto::recover_signer(&signed) {
            Ok(signer) if signer == tx.from => "native_ok",
            _ => "no_envelope",
        }
    }

    /// Re-execute an externally produced block against local state.
    ///
    /// `execute_block` *builds* a block by pulling transactions from
    /// the local mempool; this instead replays the block's already
    /// ordered transaction list. Because `coinbase` is never
    /// reconfigured (it stays `Address::ZERO` on every node) and the
    /// per-tx EVM environment is otherwise derived from values carried
    /// by the block, every node executes the identical sequence and
    /// arrives at the same EVM state. Proposer/validator rewards are
    /// carried in the block and re-credited here.
    ///
    /// Note: market-maker quotes, intents and AA bundles that
    /// `execute_block` generates locally are *not* re-run here. They
    /// are no-ops on the current chain (no active markets / privacy not
    /// activated); once trading or privacy is live this path must also
    /// replicate them for full state-root parity.
    fn apply_imported_block(&mut self, mut block: Block) -> Result<()> {
        debug_assert_eq!(block.number, self.block_number);
        let history_checkpoint = self
            .history_checkpoint
            .filter(|cp| cp.height == block.number);
        // Only worth a checkpoint near the tip; a replay of finalized
        // history cannot be reorged. Within the rollback window of the
        // network head, the sparse ones still (a node behind the other side
        // of a split keeps building on its own branch). The history
        // checkpoint's block is the exception: it is undone if the state it
        // leads to is not the one it commits to (below).
        if self.checkpoint_due(block.number) || history_checkpoint.is_some() {
            self.checkpoint_before(block.number);
        }

        // Hash-linked chain check: the incoming block must reference our
        // current head as its parent. Reject a block that forks off a
        // different history so a node never silently applies an
        // inconsistent chain. (Genesis-adjacent blocks with a zero
        // parent are allowed when we have no prior block.)
        let expected_parent = self.chain.last().map(|b| b.hash).unwrap_or(B256::ZERO);
        // A zero parent hash is only legitimate at genesis (empty local chain).
        // Previously any block with parent_hash == ZERO skipped the link check,
        // which let an injected block bypass it at any height.
        let genesis_adjacent = self.chain.is_empty();
        if !(genesis_adjacent && block.parent_hash == B256::ZERO)
            && block.parent_hash != expected_parent
        {
            anyhow::bail!(
                "parent hash mismatch at height {}: block parent {} != local head {}",
                block.number,
                block.parent_hash,
                expected_parent
            );
        }
        if let Some(cp) = history_checkpoint
            && block.hash != cp.hash
        {
            anyhow::bail!(
                "block {} hash {} is not the history checkpoint {} built into this release",
                block.number,
                block.hash,
                cp.hash
            );
        }
        let parent_ts = self.chain.last().map(|b| b.timestamp);
        if !timestamp_in_order(
            self.timestamp_order_height,
            block.number,
            block.timestamp,
            parent_ts,
        ) {
            anyhow::bail!(
                "block {} is stamped {} s before its parent",
                block.number,
                parent_ts.unwrap_or(0).saturating_sub(block.timestamp)
            );
        }

        // Open validator set: the active set for this height is decided at
        // the epoch boundary, before the proposer is authenticated against
        // the leader schedule. Idempotent, so a rejected block re-imported
        // later does not apply it twice.
        self.maybe_epoch_transition(block.number);
        self.maybe_price_rescale(block.number);
        self.maybe_market_repair(block.number);
        self.maybe_rejoin(block.number);
        self.maybe_free_token_off(block.number);
        self.maybe_market_relist(block.number);
        self.maybe_settlement_switch(block.number);

        // Authenticate the proposer: the block must be signed by the address in
        // `block.proposer`, that address must be a current validator, and it
        // must be a legitimately elected leader for this height (at some early
        // round). Without this, anyone who can deliver a gossip packet could
        // inject an arbitrary block. Genesis (height 0) is exempt, and so are
        // validator-less setups (single-node/dev), where there is no leader
        // schedule to verify against — a live network always has validators.
        if block.number > 0 && !self.consensus.validators().is_empty() {
            let (r, s, y) = block.proposer_sig.ok_or_else(|| {
                anyhow::anyhow!("imported block {} has no proposer signature", block.number)
            })?;
            let recovered = crypto::recover_block_proposer(block.number, block.hash, r, s, y)
                .map_err(|e| anyhow::anyhow!("proposer signature invalid: {e}"))?;
            if recovered != block.proposer {
                anyhow::bail!(
                    "proposer signature signer {} != block proposer {}",
                    recovered,
                    block.proposer
                );
            }
            if self.stake_of(block.proposer).is_zero() {
                anyhow::bail!(
                    "block {} proposer {} is not a staked validator",
                    block.number,
                    block.proposer
                );
            }
            // The elected leader rotates by round on timeout; accept the
            // proposer if it is the leader at any round within a bounded window.
            let is_elected_leader = (0..MAX_LEADER_ROUND_WINDOW)
                .any(|round| self.leader_for_height(block.number, round) == Some(block.proposer));
            if !is_elected_leader {
                anyhow::bail!(
                    "block {} proposer {} is not an elected leader for this height",
                    block.number,
                    block.proposer
                );
            }
        }
        // The proposer's signature covers only the hash it claims. From the
        // switch the hash must re-derive from the contents, and each
        // transaction must prove its sender: a leader could otherwise move
        // any account's funds, and any relay could edit the block in transit.
        // Checked before slot accounting so a rejected copy leaves no trace;
        // an intact copy of the same block can still be imported.
        //
        // Below the history checkpoint one part of this is relaxed, and only
        // one: a block whose hash does not re-derive is still accepted. That
        // is the history stored before importers kept the producer's receipts
        // root: they stored the receipts they rebuilt, and where a producer
        // on an older build hashed different ones (2,670,941, after the
        // 2,670,700 switch) no peer holds what the hash commits to. Every
        // other check (parent link, proposer signature and election,
        // transaction senders, timestamp, fee floor) applies as above it.
        //
        // Why that is sound: such a hash binds none of the block's contents
        // (its parent link included), so below the checkpoint the history is
        // anchored by the checkpoint block instead. Its hash is built into the
        // binary, it must re-derive here in full, and it commits to the state
        // root of the canonical chain at that height. Whatever history a peer
        // serves below it, executing that history must reproduce exactly that
        // state root (checked when the checkpoint block commits, below), or
        // the node undoes the checkpoint block and goes no further. Any fake
        // history, relaxed blocks edited included, is therefore refused at
        // the checkpoint unless it leads to the same state there, in which
        // case this node continues from the canonical state and everything
        // above is checked in full. (What a relaxed block cannot vouch for is
        // its own stored record, such as the order of transactions whose
        // effects commute, never the state.) Above the checkpoint, at the live
        // head included, a hash that does not re-derive is refused as before.
        let committed_receipts_root = if self.signed_txs_at(block.number)
            || history_checkpoint.is_some()
        {
            match self.committed_receipts_root(&block) {
                Some(root) => Some(root),
                None if self
                    .history_checkpoint
                    .is_some_and(|cp| block.number < cp.height) =>
                {
                    metrics::increment_counter!(
                        "mersennet_import_below_checkpoint_unverified_hash_total"
                    );
                    tracing::info!(
                        height = block.number,
                        block_hash = %block.hash,
                        proposer = %block.proposer,
                        "below the history checkpoint: the block hash does not re-derive from the receipts peers store; accepted on its parent link, the checkpoint checks the state it leads to"
                    );
                    None
                }
                None => anyhow::bail!(
                    "block {} hash {} does not commit to its contents",
                    block.number,
                    block.hash
                ),
            }
        } else {
            None
        };
        if self.signed_txs_at(block.number)
            && let Some(tx) = block
                .transactions
                .iter()
                .find(|tx| !self.tx_proves_sender(tx))
        {
            anyhow::bail!(
                "block {} transaction {} does not prove its sender {}",
                block.number,
                tx.canonical_hash(),
                tx.from
            );
        }
        self.record_leader_slots(block.number, block.proposer);
        if self.highest_observed_height <= block.number.saturating_add(REORG_DEPTH as u64) {
            self.audit_imported_block(&block);
        }

        // Fee floor: a block priced below the consensus floor is invalid from
        // the switch, whoever proposed it.
        let floor = self.base_fee_floor_at(block.number);
        if block.base_fee < floor {
            anyhow::bail!(
                "block {} declares base fee {} below the consensus floor {}",
                block.number,
                block.base_fee,
                floor
            );
        }
        // Match the producer's per-tx execution environment.
        self.base_fee = block.base_fee;
        // The producer flips the scheduled privacy switch before the block's
        // first tx; a node that only imports (an RPC node, or a validator
        // between its leader slots) has to flip it at the same point.
        self.auto_activate_privacy_if_scheduled();

        #[cfg(test)]
        let _ctx_serial = precompile_test_lock();
        self.orders.state.current_height = block.number;
        self.orders.state.safety_height = self.signed_tx_height;
        self.orders.state.mark_height = self.mark_price_height;
        let epoch = self.orders.state.staking.epoch_of(block.number);
        self.orders.state.update_marks(epoch);
        let orders_state = std::mem::take(&mut self.orders.state);
        let shared_orders = Arc::new(Mutex::new(orders_state));
        precompiles::set_mersennet_orders_context(shared_orders.clone());
        precompiles::set_transparent_mersennet_orders_enabled(!self.privacy_mode_activated);
        // Re-executing the block's precompile txs deterministically regenerates
        // the producer's CLOB events (the wire strips domain_events), so
        // followers store and serve the same fills/cancels as the producer.
        precompiles::set_orders_event_recording(true);

        // CRITICAL: no early return (`?`) while orders.state is taken — a
        // failed tx used to abort the import with orders.state left at
        // Default, silently destroying the entire CLOB (markets, books,
        // collateral), which the next commit then persisted. Collect the
        // error instead, restore the state unconditionally, then propagate.
        let mut import_err: Option<anyhow::Error> = None;
        let mut gas_used = 0u64;
        // Rebuild receipts from local re-execution. The wire form (`WireReceipt`)
        // drops EVM logs to save bandwidth, so a block imported over gossip would
        // otherwise carry empty `logs`/`logsBloom` — breaking eth_getLogs,
        // eth_getTransactionReceipt logs, and any token-transfer indexing on
        // every follower and the public RPC node. Re-execution is deterministic
        // and the logs are not part of `receipts_root` (success+gas+output only),
        // so this reconstructs the producer's receipts without changing the block
        // hash. This mirrors the domain-events reconstruction just below.
        let mut rebuilt_receipts: Vec<Receipt> = Vec::with_capacity(block.transactions.len());
        for tx in &block.transactions {
            let execution = if tx.tx_type == crate::shielded_evm::SHIELDED_TX_TYPE {
                self.apply_shielded_tx(tx)
            } else {
                match self.execute_tx(tx) {
                    Ok(exec) => exec,
                    Err(e) => {
                        import_err = Some(e);
                        break;
                    }
                }
            };
            gas_used = gas_used.saturating_add(execution.gas_used);
            rebuilt_receipts.push(Receipt {
                success: execution.success,
                gas_used: execution.gas_used,
                output: execution.output.clone(),
                created_address: execution.created_address,
                error: None,
                logs: execution.logs.clone(),
            });
            self.mempool.remove_mined(tx.from, tx.nonce);
        }

        precompiles::clear_mersennet_orders_context();
        precompiles::set_transparent_mersennet_orders_enabled(true);
        if block.domain_events.is_empty() {
            block.domain_events = precompiles::drain_orders_events();
        }
        precompiles::set_orders_event_recording(false);
        self.orders.state = Arc::try_unwrap(shared_orders)
            .expect("no other Arc references")
            .into_inner()
            .expect("mutex not poisoned");
        if let Some(e) = import_err {
            return Err(e);
        }

        // Good-till-date sweep — must mirror the producer's end-of-block
        // sweep in execute_block exactly, or state roots diverge.
        let _ = self.orders.state.expire_orders(block.number);

        // Replace the log-stripped wire receipts with the locally reconstructed
        // ones (see the rebuild note above). Only reached when every tx applied,
        // so the receipt list is complete and index-aligned with the tx list.
        // If they do not hash to the receipts root the block's hash commits
        // to, keep that root with the block, so the stored copy and every
        // copy served from it still re-derive the hash.
        block.receipts = rebuilt_receipts;
        block.producer_receipts_root = committed_receipts_root
            .filter(|root| *root != Self::compute_receipts_root(&block.receipts));

        // Re-credit the proposer/validator rewards the producer applied.
        self.apply_rewards(&block.rewards)?;
        self.apply_fee_split(block.number, block.base_fee, block.gas_used, block.proposer);

        // Committing the full state to disk every block dominates import
        // time during deep catch-up (execution takes milliseconds; the
        // commit serializes the whole account set and orders book). While
        // far behind the network head, commit periodically instead —
        // execution state lives in memory, so this only trades crash
        // durability: on restart the node resumes from the last committed
        // height and block-sync re-pulls the gap.
        let catching_up = self.highest_observed_height > block.number.saturating_add(64);
        let should_commit =
            !catching_up || block.number.is_multiple_of(500) || history_checkpoint.is_some();
        if should_commit {
            self.evm.state.begin_commit(block.number)?;
            let state_root = self.evm.state.commit_state(
                &self.evm.db,
                &self.orders.state,
                &self.bridge.orders_to_evm,
                &self.bridge.evm_to_orders,
                block.number,
            )?;

            // The history checkpoint anchors everything below it (see the
            // hash check above): the state this node reached by executing
            // that history must be the one the checkpoint block commits to.
            // Otherwise undo the block and go no further: the history it was
            // served is not the canonical chain, or its state drifted.
            if history_checkpoint.is_some() && state_root != block.state_root {
                metrics::increment_counter!("mersennet_history_checkpoint_state_mismatch_total");
                tracing::error!(
                    height = block.number,
                    local = %state_root,
                    checkpoint = %block.state_root,
                    "HISTORY CHECKPOINT: the state replayed up to the checkpoint is not the one its block commits to; this node stops here. Restore a snapshot: curl -fsSL https://mersennet.com/downloads/install.sh | sudo bash -s -- --reset-state"
                );
                self.undo_block(block.number);
                anyhow::bail!(
                    "block {} (history checkpoint): replayed state root {} != committed {}",
                    block.number,
                    state_root,
                    block.state_root
                );
            }

            // The canonical state root is the producer's `block.state_root`
            // (it is what the block hash commits to, what the SP1 proof binds
            // to, and what every node stores and agrees on). A local
            // re-derivation that differs here reflects a deterministic
            // produce-vs-import execution asymmetry, not a cross-node fork —
            // all nodes still store the identical canonical root. Track it as
            // a metric and log a rate-limited sample instead of flooding the
            // log every block; a genuine, growing divergence would still be
            // visible via the counter and the periodic sample.
            if block.state_root != B256::ZERO && state_root != block.state_root {
                metrics::increment_counter!("mersennet_import_state_root_recompute_diff_total");
                tracing::debug!(
                    height = block.number,
                    proposer = %block.proposer,
                    txs = block.transactions.len(),
                    local = %state_root,
                    canonical = %block.state_root,
                    "state-root recompute differs (per-block detail)"
                );
                if block.number.is_multiple_of(500) {
                    tracing::warn!(
                        height = block.number,
                        proposer = %block.proposer,
                        local = %state_root,
                        canonical = %block.state_root,
                        "imported-block local state-root recompute differs from canonical (rate-limited sample; consensus uses the canonical root)"
                    );
                }
            }

            // Mirror the producer's flat-state update so flat reads stay
            // consistent with the committed EVM state.
            {
                let mut account_changes = Vec::new();
                for (addr, info) in self.evm.db.accounts.iter() {
                    account_changes.push((
                        *addr,
                        FlatAccount {
                            balance: info.info.balance,
                            nonce: info.info.nonce,
                            code_hash: info.info.code_hash,
                            storage_root: B256::ZERO,
                        },
                    ));
                }
                let changeset = StateChangeset {
                    account_changes,
                    storage_changes: Vec::new(),
                    code_changes: Vec::new(),
                };
                let _ = self
                    .flat_state
                    .commit_block(block.number, state_root, changeset);
            }
        }

        self.evm.state.store_block(&block)?;
        if should_commit {
            self.evm.state.end_commit()?;
        }
        self.last_block_applied_at = Some(std::time::Instant::now());
        self.chain.push(block);
        self.trim_chain_window();
        self.block_number = self.block_number.saturating_add(1);
        metrics::gauge!(
            "mersennet_height",
            self.block_number.saturating_sub(1) as f64
        );
        Ok(())
    }

    pub fn mempool_is_empty(&self) -> bool {
        self.mempool.is_empty()
    }

    pub fn mempool_pending_count(&self) -> usize {
        self.mempool.pending_count()
    }

    /// Non-consuming snapshot of pending mempool transactions for P2P relay.
    pub fn mempool_pending_snapshot(&self) -> Vec<Transaction> {
        self.mempool.pending_snapshot()
    }

    /// Remember the raw signed envelope of a wallet-submitted tx so the
    /// relay can gossip it verbatim. Ethereum-format signatures only verify
    /// against the raw RLP signing payload, which peers cannot rebuild from
    /// parsed fields — relaying the envelope keeps the tx self-authenticating.
    ///
    /// When the cache fills up, only the envelopes of transactions that have
    /// left the pool are dropped. The relay re-gossips a pending transaction
    /// until it is mined, and without its envelope every retry fails the
    /// peers' signature check, stranding the sender's next nonce until this
    /// node restarts. Bounded by the pool's own size.
    pub fn cache_raw_tx(&mut self, hash: B256, raw: Vec<u8>) {
        if self.raw_tx_cache.len() >= RAW_TX_CACHE_SOFT_CAP {
            let live = self.mempool.tx_hashes();
            self.raw_tx_cache.retain(|h, _| live.contains(h));
        }
        self.raw_tx_cache.insert(hash, raw);
    }

    /// Flush the state backend; used by the shutdown path after the engine
    /// lock has been acquired (so no commit is in flight).
    pub fn flush_state(&self) -> Result<()> {
        self.evm.state.flush()
    }

    pub fn raw_tx_for(&self, hash: &B256) -> Option<Vec<u8>> {
        self.raw_tx_cache.get(hash).cloned()
    }

    pub fn mempool_queued_count(&self) -> usize {
        self.mempool.queued_count()
    }

    #[allow(dead_code)]
    pub fn export_state_snapshot(&mut self, path: impl AsRef<std::path::Path>) -> Result<B256> {
        let root = self.evm.state.commit_state(
            &self.evm.db,
            &self.orders.state,
            &self.bridge.orders_to_evm,
            &self.bridge.evm_to_orders,
            self.block_number.saturating_sub(1),
        )?;
        let height = self.block_number.saturating_sub(1);
        let evm_snapshot = self.evm.state.export_snapshot_bytes(height, root)?;

        // Phase 4 — bundle the shielded subsystems into the same
        // snapshot. The envelope is forward-compatible: legacy
        // (pre-fork) snapshots still decode via
        // `EngineSnapshotEnvelope::decode` thanks to the magic
        // prefix detection.
        let shielded_data = crate::engine_snapshot::ShieldedSnapshotData {
            state: self.shielded_evm.state.snapshot(),
            auction: self.liquidation_auction.snapshot(),
            transparent_balances: crate::engine_snapshot::encode_transparent_balances(
                &self.shielded_evm.transparent_balances,
            ),
            // The migration flag is true once a non-empty shielded
            // state exists (the migration tool has run); otherwise
            // false.
            migration_plan_applied: !self.shielded_evm.state.snapshot().leaves.is_empty(),
            code_publication_registry: self.code_publication_registry.snapshot(),
            encrypted_note_payloads: crate::engine_snapshot::encode_encrypted_note_payloads(
                &self.shielded_evm.encrypted_note_payloads,
            ),
            viewing_grants: crate::engine_snapshot::encode_viewing_grants(
                &self.shielded_evm.viewing_grants,
            ),
            viewing_grant_revocations: crate::engine_snapshot::encode_viewing_grant_revocations(
                &self.shielded_evm.viewing_grant_revocations,
            ),
        };

        let envelope = crate::engine_snapshot::EngineSnapshotEnvelope {
            height,
            chain_id: self.chain_id,
            privacy_mode_activated: self.privacy_mode_activated,
            privacy_activation_height: None, // unset on a regular export; the migration tool stamps this
            evm_snapshot,
            shielded: Some(shielded_data),
        };
        let bytes = envelope.encode()?;
        std::fs::write(path, bytes)?;
        Ok(root)
    }

    #[allow(dead_code)]
    pub fn import_state_snapshot(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<SnapshotMeta> {
        let data = std::fs::read(path)?;
        let envelope = crate::engine_snapshot::EngineSnapshotEnvelope::decode(&data)?;

        if envelope.chain_id != 0 && envelope.chain_id != self.chain_id {
            return Err(anyhow::anyhow!(
                "snapshot chain_id {} does not match local chain_id {}",
                envelope.chain_id,
                self.chain_id
            ));
        }

        // EVM side first.
        let meta = self
            .evm
            .state
            .import_snapshot_bytes(&envelope.evm_snapshot)?;
        self.evm.db = InMemoryDB::default();
        self.evm.state.load_into_db(&mut self.evm.db)?;
        self.evm
            .state
            .load_mersennet_orders(&mut self.orders.state)?;
        self.evm.state.load_bridge_queues(
            &mut self.bridge.orders_to_evm,
            &mut self.bridge.evm_to_orders,
        )?;

        // Shielded side.
        if let Some(shielded) = envelope.shielded {
            self.shielded_evm.state =
                crate::shielded_state::ShieldedState::restore(&shielded.state);
            self.liquidation_auction =
                crate::liquidation_auction::LiquidationAuction::restore(shielded.auction);
            self.shielded_evm.transparent_balances =
                crate::engine_snapshot::decode_transparent_balances(&shielded.transparent_balances);
            self.code_publication_registry =
                crate::code_publication::CodePublicationRegistry::restore(
                    shielded.code_publication_registry,
                );
            self.shielded_evm.encrypted_note_payloads =
                crate::engine_snapshot::decode_encrypted_note_payloads(
                    &shielded.encrypted_note_payloads,
                );
            self.shielded_evm.viewing_grants =
                crate::engine_snapshot::decode_viewing_grants(&shielded.viewing_grants);
            self.shielded_evm.viewing_grant_revocations =
                crate::engine_snapshot::decode_viewing_grant_revocations(
                    &shielded.viewing_grant_revocations,
                );
        }

        // Privacy-mode flags.
        self.privacy_mode_activated = envelope.privacy_mode_activated;
        if let Some(h) = envelope.privacy_activation_height {
            self.privacy_activation_height = Some(h);
        }

        self.evm.state.load_bridge_queues(
            &mut self.bridge.orders_to_evm,
            &mut self.bridge.evm_to_orders,
        )?;
        self.block_number = meta.height.saturating_add(1);
        Ok(meta)
    }

    pub fn get_balance(&mut self, address: Address) -> Result<U256> {
        Ok(self
            .evm
            .db
            .basic(address)?
            .map(|info| info.balance)
            .unwrap_or_default())
    }

    pub fn get_account_nonce(&mut self, address: Address) -> Result<u64> {
        Ok(self
            .evm
            .db
            .basic(address)?
            .map(|info| info.nonce)
            .unwrap_or_default())
    }

    pub fn get_code(&mut self, address: Address) -> Result<Bytes> {
        let info = self.evm.db.basic(address)?.unwrap_or_default();
        Ok(info.code.map(|c| c.original_bytes()).unwrap_or_default())
    }

    pub fn get_code_hash(&mut self, address: Address) -> Result<B256> {
        Ok(self
            .evm
            .db
            .basic(address)?
            .map(|info| info.code_hash)
            .unwrap_or(KECCAK_EMPTY))
    }

    pub fn published_code_attestation(&self, address: Address) -> Option<PublishedCodeAttestation> {
        self.code_publication_registry.attestation(address)
    }

    pub fn get_storage_at(&mut self, address: Address, slot: U256) -> Result<U256> {
        Ok(self.evm.db.storage(address, slot)?)
    }

    pub fn block_by_hash(&self, hash: B256) -> Option<&Block> {
        self.chain.iter().find(|block| block.hash == hash)
    }

    pub fn simulate_call(
        &mut self,
        from: Address,
        to: Option<Address>,
        data: Bytes,
        gas_limit: u64,
        value: U256,
    ) -> Result<TxExecution> {
        let result = self.simulate_call_result(from, to, data, gas_limit, value)?;
        match result {
            ExecutionResult::Success {
                gas_used,
                output,
                logs,
                ..
            } => {
                let created_address = output.address().cloned();
                Ok(TxExecution {
                    success: true,
                    gas_used,
                    output: output.into_data(),
                    created_address,
                    logs: logs
                        .into_iter()
                        .map(|log| LogEntry {
                            address: log.address,
                            topics: log.data.topics().to_vec(),
                            data: log.data.data.clone(),
                        })
                        .collect(),
                })
            }
            ExecutionResult::Revert { gas_used, output } => Ok(TxExecution {
                success: false,
                gas_used,
                output,
                created_address: None,
                logs: Vec::new(),
            }),
            ExecutionResult::Halt { gas_used, .. } => Ok(TxExecution {
                success: false,
                gas_used,
                output: Bytes::new(),
                created_address: None,
                logs: Vec::new(),
            }),
        }
    }

    /// Run a call against the current state without committing anything and
    /// return revm's own result, so a caller can tell a success, a revert
    /// (with its data) and a halt (with its reason) apart. Used by
    /// `eth_call` / `eth_estimateGas`.
    pub fn simulate_call_result(
        &mut self,
        from: Address,
        to: Option<Address>,
        data: Bytes,
        gas_limit: u64,
        value: U256,
    ) -> Result<ExecutionResult> {
        let mut env = Env::default();
        env.cfg.chain_id = self.chain_id;
        env.block.number = U256::from(self.block_number);
        env.block.coinbase = self.coinbase;
        env.block.gas_limit = U256::from(self.gas_limit_per_block);
        env.block.basefee = self.base_fee;
        env.tx.caller = from;
        env.tx.gas_limit = gas_limit;
        env.tx.gas_price = self.base_fee;
        env.tx.nonce = None;
        env.tx.chain_id = None;
        env.tx.value = value;
        env.tx.data = data;
        env.tx.transact_to = match to {
            Some(addr) => TxKind::Call(addr),
            None => TxKind::Create,
        };

        #[cfg(test)]
        let _ctx_serial = precompile_test_lock();
        let shared_orders = Arc::new(Mutex::new({
            let mut st = self.orders.state.clone();
            st.current_height = self.block_number;
            st
        }));
        precompiles::set_mersennet_orders_context(shared_orders);
        precompiles::set_transparent_mersennet_orders_enabled(!self.privacy_mode_activated);

        // Privacy-redesign Phase 4 — install shielded EVM context.
        // Take ownership for the duration of the tx, restore after.
        let shielded_evm = std::mem::take(&mut self.shielded_evm);
        let shared_shielded = Arc::new(Mutex::new(shielded_evm));
        precompiles::set_shielded_evm_context(shared_shielded.clone());

        let mut evm = Evm::builder()
            .with_db(self.evm.db.clone())
            .with_spec_id(self.spec_id)
            .with_env(Box::new(env))
            .append_handler_register(precompiles::register_mersennet_orders_precompile)
            .append_handler_register(precompiles::register_shielded_precompiles)
            .build();

        // Restore the contexts before propagating an EVM error, so a failed
        // simulation never leaves the shielded state taken.
        let result = evm.transact_preverified();
        precompiles::clear_mersennet_orders_context();
        precompiles::set_transparent_mersennet_orders_enabled(true);
        precompiles::clear_shielded_evm_context();
        drop(evm);
        self.shielded_evm = Arc::try_unwrap(shared_shielded)
            .expect("no other Arc references to shielded_evm")
            .into_inner()
            .expect("shielded_evm mutex not poisoned");

        Ok(result?.result)
    }

    pub fn deploy_contract(
        &mut self,
        from: Address,
        bytecode: Bytes,
        gas_limit: u64,
        gas_price: U256,
        nonce: u64,
        value: U256,
    ) -> Result<()> {
        let result = self.submit_tx_unsigned(Transaction {
            from,
            to: None,
            value,
            data: bytecode,
            gas_limit,
            gas_price,
            nonce,
            chain_id: Some(self.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        });
        result.map_err(|err| anyhow::anyhow!("tx rejected: {} ({})", err.code(), err))
    }

    #[allow(dead_code)]
    pub fn call_contract(
        &mut self,
        from: Address,
        to: Address,
        data: Bytes,
        gas_limit: u64,
        value: U256,
    ) -> Result<Bytes> {
        let mut env = Env::default();
        env.cfg.chain_id = self.chain_id;
        env.block.number = U256::from(self.block_number);
        env.block.coinbase = self.coinbase;
        env.block.gas_limit = U256::from(self.gas_limit_per_block);
        env.block.basefee = self.base_fee;
        env.tx.caller = from;
        env.tx.gas_limit = gas_limit;
        env.tx.gas_price = self.base_fee;
        env.tx.nonce = None;
        env.tx.chain_id = None;
        env.tx.value = value;
        env.tx.data = data;
        env.tx.transact_to = TxKind::Call(to);

        #[cfg(test)]
        let _ctx_serial = precompile_test_lock();
        let shared_orders = Arc::new(Mutex::new({
            let mut st = self.orders.state.clone();
            st.current_height = self.block_number;
            st
        }));
        precompiles::set_mersennet_orders_context(shared_orders);
        precompiles::set_transparent_mersennet_orders_enabled(!self.privacy_mode_activated);

        let shielded_evm = std::mem::take(&mut self.shielded_evm);
        let shared_shielded = Arc::new(Mutex::new(shielded_evm));
        precompiles::set_shielded_evm_context(shared_shielded.clone());

        let mut evm = Evm::builder()
            .with_db(self.evm.db.clone())
            .with_spec_id(self.spec_id)
            .with_env(Box::new(env))
            .append_handler_register(precompiles::register_mersennet_orders_precompile)
            .append_handler_register(precompiles::register_shielded_precompiles)
            .build();

        // Restore the contexts before propagating an EVM error (see
        // simulate_call_result).
        let result = evm.transact_preverified();
        precompiles::clear_mersennet_orders_context();
        precompiles::set_transparent_mersennet_orders_enabled(true);
        precompiles::clear_shielded_evm_context();
        drop(evm);
        self.shielded_evm = Arc::try_unwrap(shared_shielded)
            .expect("no other Arc references to shielded_evm")
            .into_inner()
            .expect("shielded_evm mutex not poisoned");

        Ok(result?.result.output().cloned().unwrap_or_default())
    }

    #[allow(dead_code)]
    pub fn call_u64(
        &mut self,
        from: Address,
        to: Address,
        signature: &str,
        gas_limit: u64,
    ) -> Result<Option<u64>> {
        let data = Bytes::copy_from_slice(&abi::selector(signature));
        let output = self.call_contract(from, to, data, gas_limit, U256::ZERO)?;
        Ok(abi::decode_u64(&output))
    }

    pub fn transfer(
        &mut self,
        from: Address,
        to: Address,
        value: U256,
        gas_limit: u64,
        gas_price: U256,
        nonce: u64,
    ) -> Result<()> {
        let result = self.submit_tx_unsigned(Transaction {
            from,
            to: Some(to),
            value,
            data: Bytes::new(),
            gas_limit,
            gas_price,
            nonce,
            chain_id: Some(self.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        });
        result.map_err(|err| anyhow::anyhow!("tx rejected: {} ({})", err.code(), err))
    }

    pub fn submit_batch_order(&mut self, order: BatchOrder) {
        self.fba_engine.submit_order(order);
    }

    pub fn execute_batch_auctions(&mut self) -> Vec<AuctionResult> {
        let results = self.fba_engine.execute_all();
        self.fba_engine
            .apply_results(&results, &mut self.orders.state);
        results
    }

    pub fn commit_tx(&mut self, commitment: TxCommitment) -> Result<(), CommitRevealError> {
        self.commit_reveal.commit(commitment)
    }

    pub fn reveal_tx(&mut self, reveal: TxReveal) -> Result<Bytes, CommitRevealError> {
        self.commit_reveal.reveal(reveal)
    }

    fn validate_tx_basic(&self, tx: &Transaction) -> Result<(), TxRejection> {
        self.validate_tx_basic_no_sig(tx)?;
        self.verify_tx_signature(tx)?;
        Ok(())
    }

    fn validate_tx_basic_no_sig(&self, tx: &Transaction) -> Result<(), TxRejection> {
        if tx.gas_limit > self.gas_limit_per_block {
            return Err(TxRejection::GasLimitTooHigh);
        }
        if let Some(chain_id) = tx.chain_id
            && chain_id != self.chain_id
        {
            return Err(TxRejection::InvalidChainId);
        }
        Ok(())
    }

    fn verify_tx_signature(&self, tx: &Transaction) -> Result<(), TxRejection> {
        let Some((r, s, v)) = &tx.signature else {
            return Err(TxRejection::InvalidSignature(
                "unsigned transactions are not accepted".to_string(),
            ));
        };

        let signed = SignedTransaction {
            tx: tx.clone(),
            v: U256::from(*v),
            r: *r,
            s: *s,
            tx_type: 0,
        };

        let recovered = crypto::recover_signer(&signed)
            .map_err(|e| TxRejection::InvalidSignature(e.to_string()))?;

        if recovered != tx.from {
            return Err(TxRejection::InvalidSignature(format!(
                "signer {recovered} does not match from {}",
                tx.from
            )));
        }

        Ok(())
    }

    #[allow(dead_code)]
    fn validate_tx_state(&mut self, tx: &Transaction) -> Result<(), TxRejection> {
        let account = self
            .evm
            .db
            .basic(tx.from)
            .map_err(|_| TxRejection::DatabaseError)?
            .unwrap_or_default();
        if tx.nonce < account.nonce {
            return Err(TxRejection::NonceTooLow);
        }

        if tx.gas_price < self.base_fee {
            return Err(TxRejection::GasPriceTooLow);
        }

        let gas_cost = U256::from(tx.gas_limit).saturating_mul(tx.gas_price);
        let total_cost = gas_cost.saturating_add(tx.value);
        if account.balance < total_cost {
            return Err(TxRejection::InsufficientBalance);
        }

        Ok(())
    }

    /// Dispatch a shielded (`tx_type == 0x7E`) transaction to the
    /// appropriate subsystem. Returns a synthetic [`TxExecution`] so
    /// the receipt list keeps a consistent shape with EVM-side txs.
    ///
    /// **Pre-fork behaviour**: if `privacy_mode_activated == false`,
    /// the tx is recorded as a failed execution with a deterministic
    /// error log. This is the safe default for chains pinned to the
    /// pre-privacy fork. See ADR-018.
    pub fn apply_shielded_tx(&mut self, tx: &Transaction) -> TxExecution {
        if !self.privacy_mode_activated {
            return shielded_failed_execution("privacy_mode_inactive");
        }
        let Some(envelope) = tx.shielded_payload.as_ref() else {
            return shielded_failed_execution("shielded_tx_missing_payload");
        };

        let outcome = match envelope {
            ShieldedEnvelope::Transfer(t) => self
                .shielded_evm
                .apply_shielded_transfer(t)
                .map(|_| ())
                .map_err(|e| format!("shielded_transfer:{e:?}")),
            ShieldedEnvelope::Shield(t) => self
                .shielded_evm
                .apply_shield(t)
                .map(|_| ())
                .map_err(|e| format!("shield:{e:?}")),
            ShieldedEnvelope::Unshield(t) => self
                .shielded_evm
                .apply_unshield(t)
                .map(|_| ())
                .map_err(|e| format!("unshield:{e:?}")),
            ShieldedEnvelope::Order(_) | ShieldedEnvelope::LiquidationClaim(_) => {
                // Shielded order admission happens through the
                // threshold-mempool drain at the FBA tick (A5), not
                // the per-tx path; liquidation claims arrive through
                // their own sealed-bid path. Either is a usage error
                // when seen as a 0x7E tx.
                Err("shielded_order_or_claim_via_evm_tx_path".to_string())
            }
            ShieldedEnvelope::LiquidationExecute(exec) => self
                .liquidation_auction
                .execute(&mut self.shielded_evm.state, (**exec).clone())
                .map(|_| ())
                .map_err(|e| format!("liquidation_execute:{e:?}")),
        };

        let success = outcome.is_ok();
        let mut logs = Vec::new();
        let topic = if success {
            B256::from(keccak256(b"ShieldedTxApplied(uint8)"))
        } else {
            B256::from(keccak256(b"ShieldedTxRejected(uint8,string)"))
        };
        logs.push(LogEntry {
            address: Address::ZERO,
            topics: vec![
                topic,
                B256::from_slice(&{
                    let mut padded = [0u8; 32];
                    padded[31] = envelope.discriminant();
                    padded
                }),
            ],
            data: outcome
                .as_ref()
                .err()
                .map(|s| Bytes::from(s.clone().into_bytes()))
                .unwrap_or_default(),
        });

        TxExecution {
            success,
            // Fixed shielded gas charge; refined in Workstream B
            // when the precompile-gas table goes live.
            gas_used: 50_000,
            output: Bytes::new(),
            created_address: None,
            logs,
        }
    }

    /// Compute the shielded portion of the block header. Returns a
    /// 4-tuple `(shielded_state_root, nullifier_root,
    /// shielded_event_root, state_proof)`.
    ///
    /// The digests are taken from the live shielded subsystems and the
    /// proof is generated via [`crate::state_proof::prove_block`]
    /// (mock prover today, real SP1 once `mersennet-zkp/sp1` is
    /// enabled in Workstream E).
    ///
    /// **Proof-only mode (pre-fork)**: proofs are generated and
    /// attached from genesis so the chain is verifiable before the
    /// privacy hard fork, WITHOUT flipping any privacy gating —
    /// transparent RPC, precompiles and subscriptions stay enabled
    /// until `privacy_mode_activated` is true. Pre-fork blocks carry
    /// no shielded txs and no tick, so each proof attests an empty
    /// shielded state transition (root continuity from block to
    /// block).
    fn shielded_block_header(
        &self,
        transactions: &[Transaction],
        header: &mersennet_zkp::sp1::BlockHeaderWitness,
        _gas_used: u64,
        pre_shielded_snapshot: Option<&crate::shielded_state::ShieldedSnapshot>,
        pre_transparent_balances: Option<&HashMap<Address, U256>>,
        pre_tick_witness: Option<&mersennet_zkp::sp1::ShieldedTickWitness>,
    ) -> Result<(
        B256,
        B256,
        B256,
        Option<crate::zk_proofs::StateTransitionProof>,
    )> {
        // The canonical block hash is fully determined by the header
        // witness, so the SP1 proof binds to exactly the hash the block
        // carries.
        let block_hash = B256::from(mersennet_zkp::sp1::derive_block_hash(
            self.block_number,
            header,
        ));
        let shielded_state_root = B256::from(self.shielded_evm.state.current_root().to_bytes());
        // Cheap nullifier-root digest: a real SMT lives in
        // ShieldedState (Workstream A7 persistence) — for header
        // commitment purposes we hash the canonical count.
        let mut nbuf = Vec::with_capacity(16);
        nbuf.extend_from_slice(&(self.shielded_evm.state.nullifier_count() as u64).to_le_bytes());
        let nullifier_root = keccak256(&nbuf);

        // Shielded event root: reuse the canonical root pinned in
        // `run_shielded_tick`, which hashes the same
        // `CanonicalShieldedEvent` list the SP1 executor re-derives.
        // Hashing `DomainEvent` bincode here instead would use a
        // different encoding and make `prove_block`'s event-root
        // equality check fail on every block with shielded activity.
        let host_shielded_event_root = if self.privacy_mode_activated {
            self.shielded_tick_event_root
        } else {
            // Proof-only mode: no shielded tick ran, so re-derive the
            // canonical event list the SP1 executor rebuilds for an
            // empty block (a single ShieldedRootAdvanced entry) instead
            // of using the never-pinned tick root.
            let events = mersennet_zkp::sp1::build_shielded_tick_events(
                self.block_number,
                0,
                &[],
                &[],
                self.shielded_evm.state.current_root().to_bytes(),
            );
            B256::from(mersennet_zkp::sp1::shielded_event_root(&events))
        };
        let market_state_hash = crate::state_proof::snapshot_subsystem_digests(
            &self.shielded_orders,
            &self.liquidation_auction,
            &self.shielded_evm,
        )
        .market_state_hash;

        // Drive the (mock) SP1 prover. Returns `None` when proving
        // fails — the block is still produced, but it won't pass the
        // light-client gate. Real validators will gate finalisation
        // on `state_proof.is_some()` post-fork.
        let request = crate::state_proof::BlockProofRequest {
            block_number: self.block_number,
            timestamp: 0,
            prev_state_root: self
                .chain
                .last()
                .map(|b| b.shielded_state_root)
                .unwrap_or(B256::ZERO),
            prev_nullifier_root: self
                .chain
                .last()
                .map(|b| b.nullifier_root)
                .unwrap_or(B256::ZERO),
            header: header.clone(),
            txs: crate::state_proof::encode_block_txs(transactions),
            prev_market_state: Vec::new(),
            block_hash,
            expected_market_state_hash: market_state_hash,
            prev_shielded_state: pre_shielded_snapshot
                .map(crate::state_proof::shielded_state_witness)
                .unwrap_or_default(),
            transparent_balances: pre_transparent_balances
                .map(crate::state_proof::transparent_balance_entries)
                .unwrap_or_default(),
            pre_tick_witness: pre_tick_witness.cloned().unwrap_or_default(),
        };
        let state_proof_result = crate::state_proof::prove_block(
            &request,
            &self.shielded_evm.state,
            host_shielded_event_root,
        );
        let proof_required = self.sp1_proof_required;
        let state_proof = match state_proof_result {
            Ok(proof) => Some(proof),
            Err(err) if proof_required => {
                return Err(anyhow::anyhow!(
                    "mandatory SP1 proof generation failed: {err}"
                ));
            }
            Err(err) => {
                tracing::warn!(error = ?err, block = self.block_number, "SP1 proof generation failed; falling back to host-derived shielded header fields");
                None
            }
        };

        let (shielded_state_root, nullifier_root, shielded_event_root) = state_proof
            .as_ref()
            .map(|proof| {
                (
                    proof.new_state_root,
                    proof.new_nullifier_root,
                    proof.shielded_event_root,
                )
            })
            .unwrap_or((
                shielded_state_root,
                nullifier_root,
                host_shielded_event_root,
            ));

        Ok((
            shielded_state_root,
            nullifier_root,
            shielded_event_root,
            state_proof,
        ))
    }

    /// Run the per-block shielded tick:
    ///
    /// 1. Drain decrypted intents from the threshold-encrypted
    ///    mempool (a no-op until the BLS provider in D3 is wired).
    /// 2. Iterate every shielded market and run its uniform-price
    ///    auction. Emit one [`ShieldedEvent::FbaCleared`] per market
    ///    that traded a non-zero clearing volume.
    /// 3. Settle the block's sealed-bid liquidation auctions. Emit
    ///    one [`ShieldedEvent::LiquidationSettled`] per winner.
    /// 4. Emit a [`ShieldedEvent::ShieldedRootAdvanced`] summarising
    ///    the post-tick canonical state. Light clients sync off this.
    fn run_shielded_tick(&mut self) {
        let admitted_intent_count = self.admit_decrypted_threshold_orders();
        let fba_events = self.run_shielded_market_auctions();
        let liquidation_events = self.settle_shielded_liquidations();

        // Step 4 — emit the new shielded-state root for light clients.
        let new_root = self.shielded_evm.state.current_root().to_bytes();
        metrics::counter!("mersennet_shielded_root_advanced_total", 1);
        let snap = self.shielded_evm.state.snapshot();
        metrics::gauge!("mersennet_shielded_notes_total", snap.leaves.len() as f64);
        metrics::gauge!(
            "mersennet_shielded_nullifiers_total",
            snap.nullifiers.len() as f64
        );
        metrics::gauge!(
            "mersennet_privacy_mode_active",
            if self.privacy_mode_activated {
                1.0
            } else {
                0.0
            }
        );
        metrics::gauge!(
            "mersennet_privacy_activation_height",
            self.privacy_activation_height.unwrap_or(0) as f64
        );
        let events = build_shielded_tick_events(
            self.block_number,
            admitted_intent_count,
            &fba_events,
            &liquidation_events,
            new_root,
        );
        // Pin the canonical event root from the exact list the SP1
        // executor re-derives, so `prove_block`'s equality check
        // against the host root can actually succeed on blocks with
        // shielded activity.
        self.shielded_tick_event_root =
            B256::from(mersennet_zkp::sp1::shielded_event_root(&events));
        self.pending_events.extend(
            events
                .into_iter()
                .map(Self::domain_event_from_canonical_shielded_event),
        );
    }

    fn admit_decrypted_threshold_orders(&mut self) -> u64 {
        // Step 1 — drain decrypted intents and replay canonical
        // order admission from the recovered plaintext payloads.
        let mut drained = self.threshold_mempool.drain_decrypted(usize::MAX);
        drained.sort_by_key(|(intent_id, _)| intent_id.0);
        if !drained.is_empty() {
            metrics::counter!(
                "mersennet_threshold_mempool_admitted_total",
                drained.len() as u64
            );
            for (intent_id, plaintext) in &drained {
                let payload = match decode_threshold_order_intent(plaintext) {
                    Ok(payload) => payload,
                    Err(err) => {
                        tracing::warn!(intent_id = %hex::encode(intent_id.as_slice()), error = ?err, "failed to decode decrypted order intent");
                        continue;
                    }
                };
                let oracle_price = self
                    .shielded_orders
                    .oracle_price_for_market(payload.tx.market_id)
                    .unwrap_or_default();
                if let Err(err) = self.shielded_orders.admit_intent(
                    &mut self.shielded_evm.state,
                    payload.tx,
                    payload.intent,
                    oracle_price,
                ) {
                    tracing::warn!(intent_id = %hex::encode(intent_id.as_slice()), error = ?err, "shielded order admission failed");
                }
            }
        }
        metrics::gauge!(
            "mersennet_threshold_mempool_pending",
            self.threshold_mempool.pending_count() as f64
        );
        drained.len() as u64
    }

    fn run_shielded_market_auctions(&mut self) -> Vec<CanonicalShieldedEvent> {
        // Step 2 — uniform-price auction per market.
        let mut events = Vec::new();
        let market_ids = self.shielded_orders.market_ids_in_canonical_order();
        for market_id in market_ids {
            match self.shielded_orders.run_fba(market_id) {
                Ok(result) => {
                    if !result.matched_size.is_zero() {
                        metrics::counter!(
                            "mersennet_fba_cleared_total",
                            1,
                            "market_id" => market_id.0.to_string()
                        );
                        // Gauges carry only market-level aggregates;
                        // no per-trader labels (CI K2).
                        metrics::gauge!(
                            "mersennet_fba_clearing_price",
                            f64_from_u256(result.clearing_price),
                            "market_id" => market_id.0.to_string()
                        );
                        metrics::gauge!(
                            "mersennet_fba_matched_size",
                            f64_from_u256(result.matched_size),
                            "market_id" => market_id.0.to_string()
                        );
                        events.push(CanonicalShieldedEvent::FbaCleared {
                            market_id: market_id.0,
                            clearing_price: Self::u256_bytes(result.clearing_price),
                            matched_size: Self::u256_bytes(result.matched_size),
                            intent_count: result.fills.len() as u64,
                        });
                    }
                }
                Err(err) => {
                    tracing::warn!(market = %market_id.0, error = ?err, "shielded FBA failed");
                }
            }
        }
        events
    }

    fn settle_shielded_liquidations(&mut self) -> Vec<CanonicalShieldedEvent> {
        // Step 3 — settle sealed-bid liquidations. Runtime and zk replay
        // now consume the same witness-level settlement result, including
        // canonical event emission.
        let settlement = self
            .liquidation_auction
            .settle_block_witness(self.block_number);
        for winner in &settlement.winners {
            metrics::counter!("mersennet_liquidation_auctions_settled_total", 1);
            let _ = winner;
        }
        metrics::gauge!(
            "mersennet_liquidator_count",
            self.liquidation_auction.liquidators.len() as f64
        );
        settlement.events
    }

    fn domain_event_from_canonical_shielded_event(event: CanonicalShieldedEvent) -> DomainEvent {
        DomainEvent::Shielded(match event {
            CanonicalShieldedEvent::FbaCleared {
                market_id,
                clearing_price,
                matched_size,
                intent_count,
            } => crate::events::ShieldedEvent::FbaCleared {
                market_id: MarketId(market_id),
                clearing_price: Self::u256_from_bytes(clearing_price),
                matched_size: Self::u256_from_bytes(matched_size),
                intent_count,
            },
            CanonicalShieldedEvent::MempoolBatchAdmitted {
                block_number,
                intent_count,
            } => crate::events::ShieldedEvent::MempoolBatchAdmitted {
                block_number,
                intent_count,
            },
            CanonicalShieldedEvent::LiquidationSettled {
                market_id,
                winner_bond_commitment,
                winning_bid,
            } => crate::events::ShieldedEvent::LiquidationSettled {
                market_id: MarketId(market_id),
                winner_bond_commitment,
                winning_bid: Self::u256_from_bytes(winning_bid),
            },
            CanonicalShieldedEvent::ShieldedRootAdvanced {
                block_number,
                new_root,
                notes_added,
                nullifiers_added,
            } => crate::events::ShieldedEvent::ShieldedRootAdvanced {
                block_number,
                new_root,
                notes_added,
                nullifiers_added,
            },
        })
    }

    fn u256_bytes(value: U256) -> U256Bytes {
        let mut out = [0u8; 32];
        for (index, limb) in value.as_limbs().iter().enumerate() {
            out[index * 8..(index + 1) * 8].copy_from_slice(&limb.to_le_bytes());
        }
        U256Bytes(out)
    }

    fn u256_from_bytes(value: U256Bytes) -> U256 {
        let limbs = value
            .0
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .collect::<Vec<_>>();
        U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]])
    }

    fn execute_tx(&mut self, tx: &Transaction) -> Result<TxExecution> {
        let mut env = Env::default();
        env.cfg.chain_id = self.chain_id;
        env.block.number = U256::from(self.block_number);
        env.block.coinbase = self.coinbase;
        env.block.gas_limit = U256::from(self.gas_limit_per_block);
        env.block.basefee = self.base_fee;
        env.tx.caller = tx.from;
        env.tx.gas_limit = tx.gas_limit;
        env.tx.gas_price = tx.gas_price;
        env.tx.nonce = Some(tx.nonce);
        env.tx.chain_id = Some(tx.chain_id.unwrap_or(self.chain_id));
        env.tx.value = tx.value;
        env.tx.data = tx.data.clone();
        env.tx.transact_to = match tx.to {
            Some(to) => TxKind::Call(to),
            None => TxKind::Create,
        };

        // Privacy-redesign Phase 4 — install shielded EVM context.
        let shielded_evm = std::mem::take(&mut self.shielded_evm);
        let shared_shielded = Arc::new(Mutex::new(shielded_evm));
        precompiles::set_shielded_evm_context(shared_shielded.clone());
        let publication_registry = std::mem::take(&mut self.code_publication_registry);
        let shared_publication = Arc::new(Mutex::new(publication_registry));
        // The publication precompile only reads code hashes; snapshot just
        // those instead of cloning the whole database (see
        // `CodePublicationContext::code_hashes`).
        let code_hashes: std::collections::HashMap<Address, B256> = self
            .evm
            .db
            .accounts
            .iter()
            .map(|(addr, acc)| (*addr, acc.info.code_hash))
            .collect();
        precompiles::set_code_publication_context(
            shared_publication.clone(),
            code_hashes,
            self.block_number,
        );

        // Move the database into the EVM rather than cloning it — a full
        // `InMemoryDB` clone per transaction dominated execution time. The
        // db is restored below on every path (including errors) before `?`
        // can propagate.
        let mut evm = Evm::builder()
            .with_db(std::mem::take(&mut self.evm.db))
            .with_spec_id(self.spec_id)
            .with_env(Box::new(env))
            .append_handler_register(precompiles::register_mersennet_orders_precompile)
            .append_handler_register(precompiles::register_shielded_precompiles)
            .append_handler_register(precompiles::register_code_publication_precompile)
            .build();

        precompiles::set_transparent_mersennet_orders_enabled(!self.privacy_mode_activated);
        let result = evm.transact_commit();
        self.evm.db = std::mem::take(&mut evm.context.evm.db);
        precompiles::set_transparent_mersennet_orders_enabled(true);
        precompiles::clear_shielded_evm_context();
        precompiles::clear_code_publication_context();
        drop(evm);
        self.shielded_evm = Arc::try_unwrap(shared_shielded)
            .expect("no other Arc references to shielded_evm")
            .into_inner()
            .expect("shielded_evm mutex not poisoned");
        self.code_publication_registry = Arc::try_unwrap(shared_publication)
            .expect("no other Arc references to code_publication_registry")
            .into_inner()
            .expect("code_publication_registry mutex not poisoned");
        // Propagate an execution error only after the db and contexts have
        // been restored, so a failed tx can never wipe engine state.
        let result = result?;
        self.evm.state.mark_dirty(tx.from);
        if let Some(to) = tx.to {
            self.evm.state.mark_dirty(to);
        }
        self.evm.state.mark_dirty(self.coinbase);
        let execution = match result {
            ExecutionResult::Success {
                gas_used,
                output,
                logs,
                ..
            } => TxExecution {
                success: true,
                gas_used,
                output: output.clone().into_data(),
                created_address: output.address().cloned(),
                logs: logs
                    .into_iter()
                    .map(|log| LogEntry {
                        address: log.address,
                        topics: log.data.topics().to_vec(),
                        data: log.data.data.clone(),
                    })
                    .collect(),
            },
            ExecutionResult::Revert { gas_used, output } => TxExecution {
                success: false,
                gas_used,
                output,
                created_address: None,
                logs: Vec::new(),
            },
            ExecutionResult::Halt { gas_used, .. } => TxExecution {
                success: false,
                gas_used,
                output: Bytes::new(),
                created_address: None,
                logs: Vec::new(),
            },
        };

        if let Some(addr) = &execution.created_address {
            self.evm.state.mark_dirty(*addr);
            self.code_publication_registry
                .record_deployment(*addr, tx.from);
        }

        Ok(execution)
    }

    #[allow(clippy::too_many_arguments)]
    /// Build the canonical block-header witness. `derive_block_hash`
    /// over this witness is the block hash; the same witness is fed to
    /// the SP1 proof so the proof binds to exactly that hash.
    #[allow(clippy::too_many_arguments)]
    fn header_witness(
        &self,
        gas_used: u64,
        tx_count: u64,
        parent_hash: B256,
        timestamp: u64,
        tx_root: B256,
        state_root: B256,
        receipts_root: B256,
    ) -> mersennet_zkp::sp1::BlockHeaderWitness {
        let mut coinbase_bytes = [0u8; 20];
        coinbase_bytes.copy_from_slice(self.coinbase.as_slice());
        mersennet_zkp::sp1::BlockHeaderWitness {
            chain_id: self.chain_id,
            gas_limit: self.gas_limit_per_block,
            gas_used,
            base_fee_be: self.base_fee.to_be_bytes::<32>(),
            coinbase: coinbase_bytes,
            tx_count,
            parent_hash: parent_hash.0,
            timestamp,
            tx_root: tx_root.0,
            state_root: state_root.0,
            receipts_root: receipts_root.0,
        }
    }

    /// Does the block's hash commit to its own header? The import path
    /// authenticates the proposer's signature over the hash it is given but
    /// never re-derives it. The producer hashes the engine coinbase (zero on
    /// every node) and only then stamps its address into the block, so both
    /// are tried.
    pub fn header_commits_to_hash(&self, block: &Block) -> bool {
        self.committed_receipts_root(block).is_some()
    }

    /// The receipts root under which the block's hash re-derives from its
    /// contents: the root of `receipts`, or else the `producer_receipts_root`
    /// the block carries. `None` if neither does.
    ///
    /// Accepting the carried root binds the block exactly as much as wire
    /// receipts do: either way the receipts root is a value the sender
    /// supplies (an importer never compares receipts with its own execution),
    /// and every other component of the hash (parent, timestamp, gas, signed
    /// transaction root, state root, ...) still has to match it.
    fn committed_receipts_root(&self, block: &Block) -> Option<B256> {
        let tx_root = Self::compute_tx_root(&block.transactions, self.signed_txs_at(block.number));
        let own = Self::compute_receipts_root(&block.receipts);
        let carried = block.producer_receipts_root.filter(|root| *root != own);
        [Some(own), carried].into_iter().flatten().find(|root| {
            [self.coinbase, block.coinbase].iter().any(|coinbase| {
                self.derive_block_hash_from(block, tx_root, *root, *coinbase) == block.hash
            })
        })
    }

    /// The hash the block's contents derive with the engine coinbase (what a
    /// producer hashes before stamping its address into the block), under the
    /// receipts root the block commits to (`producer_receipts_root` when it
    /// carries one).
    pub fn derive_block_hash(&self, block: &Block) -> B256 {
        self.derive_block_hash_with(block, self.coinbase)
    }

    fn derive_block_hash_with(&self, block: &Block, coinbase: Address) -> B256 {
        let tx_root = Self::compute_tx_root(&block.transactions, self.signed_txs_at(block.number));
        let receipts_root = block
            .producer_receipts_root
            .unwrap_or_else(|| Self::compute_receipts_root(&block.receipts));
        self.derive_block_hash_from(block, tx_root, receipts_root, coinbase)
    }

    fn derive_block_hash_from(
        &self,
        block: &Block,
        tx_root: B256,
        receipts_root: B256,
        coinbase: Address,
    ) -> B256 {
        let mut coinbase_bytes = [0u8; 20];
        coinbase_bytes.copy_from_slice(coinbase.as_slice());
        let witness = mersennet_zkp::sp1::BlockHeaderWitness {
            chain_id: block.chain_id,
            gas_limit: block.gas_limit,
            gas_used: block.gas_used,
            base_fee_be: block.base_fee.to_be_bytes::<32>(),
            coinbase: coinbase_bytes,
            tx_count: block.transactions.len() as u64,
            parent_hash: block.parent_hash.0,
            timestamp: block.timestamp,
            tx_root: tx_root.0,
            state_root: block.state_root.0,
            receipts_root: receipts_root.0,
        };
        B256::from(mersennet_zkp::sp1::derive_block_hash(
            block.number,
            &witness,
        ))
    }

    /// Keccak Merkle-ish root over the ordered transaction hashes. A
    /// simple sequential keccak accumulator is sufficient to bind the
    /// exact transaction list + order into the block hash. With `signed`,
    /// each transaction is committed with its sender and signature, so no
    /// part of it can change without changing the block hash.
    fn compute_tx_root(transactions: &[Transaction], signed: bool) -> B256 {
        if transactions.is_empty() {
            return B256::ZERO;
        }
        let mut buf = Vec::with_capacity(transactions.len() * 32);
        for tx in transactions {
            let leaf = if signed {
                Self::signed_tx_commitment(tx)
            } else {
                crate::crypto::tx_signing_hash(tx)
            };
            buf.extend_from_slice(leaf.as_slice());
        }
        keccak256(&buf)
    }

    fn signed_tx_commitment(tx: &Transaction) -> B256 {
        if let Some(raw) = &tx.raw {
            return keccak256(raw);
        }
        let mut buf = Vec::with_capacity(32 + 20 + 72);
        buf.extend_from_slice(crate::crypto::tx_signing_hash(tx).as_slice());
        buf.extend_from_slice(tx.from.as_slice());
        if let Some((r, s, v)) = tx.signature {
            buf.extend_from_slice(&r.to_be_bytes::<32>());
            buf.extend_from_slice(&s.to_be_bytes::<32>());
            buf.extend_from_slice(&v.to_be_bytes());
        }
        keccak256(&buf)
    }

    /// Keccak accumulator over the receipts (success + gas + output) so
    /// the block hash binds execution results, not just inputs.
    fn compute_receipts_root(receipts: &[Receipt]) -> B256 {
        if receipts.is_empty() {
            return B256::ZERO;
        }
        let mut buf = Vec::new();
        for r in receipts {
            buf.push(if r.success { 1u8 } else { 0u8 });
            buf.extend_from_slice(&r.gas_used.to_be_bytes());
            buf.extend_from_slice(r.output.as_ref());
        }
        keccak256(&buf)
    }

    /// Sum of every account balance currently held in state. The full
    /// ledger is mirrored in memory (`load_into_db` loads all accounts
    /// from the backing store), so this is a complete total-supply
    /// figure used by the per-block conservation-of-value invariant.
    fn sum_all_balances(&self) -> U256 {
        self.evm
            .db
            .accounts
            .values()
            .fold(U256::ZERO, |acc, account| {
                acc.saturating_add(account.info.balance)
            })
    }

    fn apply_rewards(&mut self, rewards: &[Reward]) -> Result<()> {
        for reward in rewards {
            if reward.amount.is_zero() {
                continue;
            }
            // Delegated-staking split: delegators earn a pro-rata share of
            // the validator's reward (minus commission). The cut is credited
            // to the staking escrow; delegators claim it via the precompile.
            // Deterministic across produce/import (same state, same stake).
            let delegator_cut = {
                let st = &self.orders.state.staking;
                let h = st.params.delegator_share_height;
                // Blocks before the switch replay with the consensus stake.
                let self_stake = if h > 0 && self.block_number >= h {
                    st.self_stake_of(reward.address)
                } else {
                    self.stake_of(reward.address)
                };
                self.orders
                    .state
                    .staking
                    .on_reward(reward.address, reward.amount, self_stake)
            };
            if !delegator_cut.is_zero() {
                self.credit_balance(crate::precompile_abi::STAKING_PRECOMPILE, delegator_cut);
            }
            let validator_amount = reward.amount.saturating_sub(delegator_cut);
            if validator_amount.is_zero() {
                continue;
            }
            // The validator's share goes to the operator wallet once
            // `rewards_to_operator_height` is reached (the node key is an
            // identity, not a wallet anyone wants to hold funds on); before
            // that, and for identities without a registration, to the
            // identity itself. Registry + height are state, so this is
            // identical on producer and importer.
            let recipient = self
                .orders
                .state
                .staking
                .reward_recipient(reward.address, self.block_number);
            // See `credit_balance`: a recipient first seen through an RPC
            // balance query is cached as `NotExisting`; the credit must make
            // it exist or this node's state root parts from the network's.
            self.credit_balance(recipient, validator_amount);
        }
        Ok(())
    }

    fn next_base_fee(&self, gas_used: u64) -> U256 {
        let floor = self.base_fee_floor_at(self.block_number.saturating_add(1));
        self.next_base_fee_unfloored(gas_used).max(floor)
    }

    fn next_base_fee_unfloored(&self, gas_used: u64) -> U256 {
        let target = self.fee_target_gas.max(1);
        if gas_used == target {
            return self.base_fee;
        }

        let gas_used_u256 = U256::from(gas_used);
        let target_u256 = U256::from(target);
        let base_fee = self.base_fee.max(U256::from(1u64));
        let denominator = U256::from(self.fee_max_change_denominator.max(1));

        if gas_used > target {
            let delta = gas_used_u256.saturating_sub(target_u256);
            let fee_delta = base_fee
                .saturating_mul(delta)
                .checked_div(target_u256)
                .unwrap_or(U256::ZERO)
                .checked_div(denominator)
                .unwrap_or(U256::ZERO);
            base_fee.saturating_add(fee_delta).max(U256::from(1u64))
        } else {
            let delta = target_u256.saturating_sub(gas_used_u256);
            let fee_delta = base_fee
                .saturating_mul(delta)
                .checked_div(target_u256)
                .unwrap_or(U256::ZERO)
                .checked_div(denominator)
                .unwrap_or(U256::ZERO);
            base_fee.saturating_sub(fee_delta).max(U256::from(1u64))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{DomainEvent, ShieldedEvent};
    use crate::mersennet_orders::{Market, MarketStatus};
    use crate::shielded_orders::{DecryptedIntent, ShieldedOrderTx, ThresholdOrderIntent};
    use mersennet_zkp::Fr;
    use mersennet_zkp::noir::{Circuit, MockVerifier};
    use mersennet_zkp::note::Note;
    #[cfg(feature = "sp1")]
    use std::sync::{Mutex, OnceLock};
    use tempfile::tempdir;

    fn fresh_inactive_engine() -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let engine = Engine::new_with_backend(131071, sub, "redb");
        std::mem::forget(dir);
        engine
    }

    fn fresh_engine() -> Engine {
        let mut engine = fresh_inactive_engine();
        engine.activate_privacy_mode();
        engine
    }

    #[cfg(feature = "sp1")]
    fn env_lock() -> &'static Mutex<()> {
        static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        ENV_LOCK.get_or_init(|| Mutex::new(()))
    }

    #[cfg(feature = "sp1")]
    struct EnvVarGuard {
        key: &'static str,
        value: Option<std::ffi::OsString>,
    }

    #[cfg(feature = "sp1")]
    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self {
                key,
                value: previous,
            }
        }
    }

    #[cfg(feature = "sp1")]
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.value {
                Some(value) => unsafe {
                    std::env::set_var(self.key, value);
                },
                None => unsafe {
                    std::env::remove_var(self.key);
                },
            }
        }
    }

    fn market(id: u64) -> Market {
        Market {
            id: MarketId(id),
            symbol: format!("M{id}"),
            tick_size: U256::from(10u64),
            lot_size: U256::from(1u64),
            last_price: U256::from(1_000u64),
            status: MarketStatus::Active,
        }
    }

    fn build_threshold_order_intent(
        engine: &Engine,
        market_id: MarketId,
        side: Side,
        price: U256,
        size: U256,
        owner_pk: Fr,
        seed: u64,
    ) -> ThresholdOrderIntent {
        let poseidon = &engine.shielded_orders.poseidon;
        let collateral = Note {
            value: 1_000_000_000,
            asset_id: 0,
            owner_pk,
            rho: Fr::from_u64(seed),
            psi: Fr::from_u64(seed + 1),
        };
        let spend_sk = Fr::from_u64(seed + 0xdead);
        let nullifier = collateral.nullifier(poseidon, &spend_sk).0;
        let new_collateral = Note {
            value: 999_900_000,
            asset_id: 0,
            owner_pk,
            rho: Fr::from_u64(seed + 100),
            psi: Fr::from_u64(seed + 101),
        };
        let new_commitment = new_collateral.commit(poseidon).0;
        let price_band =
            u32::try_from((price / engine.shielded_orders.price_tick).as_limbs()[0]).unwrap();
        let size_band =
            u32::try_from(size.div_ceil(engine.shielded_orders.size_lot).as_limbs()[0]).unwrap();
        let oracle_price = U256::from(1_000u64);
        let imm_required = engine
            .shielded_orders
            .derive_imm_required(market_id, price_band, size_band, oracle_price)
            .unwrap();
        let salt = Fr::from_u64(seed + 0xbeef);
        let side_fr = match side {
            Side::Buy => Fr::ZERO,
            Side::Sell => Fr::ONE,
        };
        let side_hash = poseidon.hash_two(&side_fr, &salt);
        let anchor_root = engine.shielded_evm.state.current_root();
        let public_inputs = vec![
            anchor_root,
            nullifier,
            new_commitment,
            Fr::from_u64(market_id.0),
            side_hash,
            Fr::from_u64(price_band as u64),
            Fr::from_u64(size_band as u64),
            Fr::from_u64(oracle_price.as_limbs()[0]),
            Fr::from_u64(imm_required.as_limbs()[0]),
        ];
        let proof = MockVerifier::new().prove(Circuit::OrderPlace, public_inputs);
        ThresholdOrderIntent {
            tx: ShieldedOrderTx {
                anchor_root,
                nullifier,
                new_commitment,
                market_id,
                side_hash,
                price_band,
                size_band,
                oracle_price,
                imm_required,
                encrypted_payload: Vec::new(),
                proof,
                tif: TimeInForce::Gtc,
            },
            intent: DecryptedIntent {
                side,
                price,
                size,
                owner_pk,
                salt,
            },
        }
    }

    #[test]
    fn run_shielded_tick_admits_decrypted_threshold_order_payload() {
        let mut engine = fresh_engine();
        let market = market(7);
        engine.shielded_orders.add_market(market.clone());
        engine
            .shielded_orders
            .markets
            .get_mut(&market.id)
            .unwrap()
            .last_price = U256::from(1_000u64);

        let threshold_intent = build_threshold_order_intent(
            &engine,
            market.id,
            Side::Buy,
            U256::from(100u64),
            U256::from(5u64),
            Fr::from_u64(0xa11ce),
            1,
        );
        let plaintext = bincode::serialize(&threshold_intent).unwrap();
        engine
            .threshold_mempool
            .insert_decrypted_for_test(B256::from([0x11; 32]), plaintext);

        engine.run_shielded_tick();

        let book = engine.shielded_orders.books.get(&market.id).unwrap();
        assert_eq!(book.bids.len(), 1);
        assert_eq!(book.total_bid_size(), U256::from(5u64));
        assert_eq!(engine.threshold_mempool.decrypted_count(), 0);
        assert!(engine.pending_events.iter().any(|event| matches!(
            event,
            DomainEvent::Shielded(ShieldedEvent::MempoolBatchAdmitted {
                intent_count: 1,
                ..
            })
        )));
    }

    #[cfg(feature = "sp1")]
    #[test]
    fn execute_block_fails_closed_when_privacy_fork_enables_required_sp1_proofs() {
        let _env_guard = env_lock().lock().unwrap();
        let _prove_adapter = EnvVarGuard::set(
            "MERSENNET_SP1_PROVE_ADAPTER",
            "definitely-not-a-real-sp1-prover",
        );
        let _verify_adapter = EnvVarGuard::set(
            "MERSENNET_SP1_VERIFY_ADAPTER",
            "definitely-not-a-real-sp1-verifier",
        );
        let _mode = EnvVarGuard::set("MERSENNET_SP1_MODE", "local");

        let mut engine = fresh_inactive_engine();
        engine.block_number = 3;
        engine.set_privacy_activation_height(3);

        let error = engine.execute_block().unwrap_err();

        assert!(engine.privacy_mode_activated());
        assert!(engine.sp1_proof_required);
        assert!(
            error
                .to_string()
                .contains("mandatory SP1 proof generation failed"),
            "unexpected error: {error:#}"
        );
    }
}

#[cfg(test)]
thread_local! {
    /// Tests only: seconds added to the clock when a block is stamped. The
    /// reorg tests set it per side of a split, so two engines that build
    /// competing branches within the same wall-clock second still produce
    /// different blocks, as the sides of a real split do. Without it those tests
    /// failed often, and on slower machines always (identical blocks: no fork).
    pub(crate) static TEST_CLOCK_SKEW_SECS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 0 outside tests: production stamps blocks with the wall clock only.
#[inline]
fn test_clock_skew_secs() -> u64 {
    #[cfg(test)]
    {
        TEST_CLOCK_SKEW_SECS.with(|c| c.get())
    }
    #[cfg(not(test))]
    {
        0
    }
}

#[cfg(test)]
mod reorg_tests {
    use super::*;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    fn engine() -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let e = Engine::new_with_backend(131071, sub, "redb");
        std::mem::forget(dir);
        e
    }

    /// Four deterministic validator keys; imports authenticate the proposer
    /// signature against the leader schedule, so blocks must be signed by
    /// the elected leader (`leader_for_height` = sorted addresses, (h+r)%4).
    fn keys() -> Vec<k256::ecdsa::SigningKey> {
        (1u8..=4)
            .map(|b| k256::ecdsa::SigningKey::from_bytes(&[b; 32].into()).unwrap())
            .collect()
    }

    fn validators() -> Vec<Address> {
        keys()
            .iter()
            .map(crate::crypto::address_from_signing_key)
            .collect()
    }

    fn with_validators(mut e: Engine) -> Engine {
        for v in validators() {
            e.add_validator(v, U256::from(1_000_000u64)).unwrap();
        }
        e
    }

    /// Produce a block as the leader elected for the engine's next height at
    /// round `round`, signing it like the node binary does.
    fn produce_as_leader(e: &mut Engine, round: u64) -> Block {
        let leader = e.leader_for_height(e.block_number, round).expect("leader");
        let key = keys()
            .into_iter()
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .expect("leader key");
        // `self.coinbase` stays Address::ZERO on every node (production
        // invariant: the import path re-executes with the local coinbase, so
        // it must be identical everywhere); only the block's fields name the
        // proposer.
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        let (r, s_, v) = crate::crypto::sign_block_proposal(b.number, b.hash, &key);
        b.proposer_sig = Some((r, s_, v));
        // The engine keeps its own copy of the block in `chain`; mirror the
        // signature there too, as the producer path does before broadcast.
        if let Some(last) = e.chain.last_mut()
            && last.number == b.number
        {
            last.proposer = leader;
            last.proposer_sig = b.proposer_sig;
        }
        b
    }

    /// A full raw-envelope cache drops only the envelopes of transactions that
    /// left the pool, so the relay can still re-gossip every pending one.
    #[test]
    fn raw_envelopes_of_pending_txs_survive_a_full_cache() {
        let mut e = with_validators(engine());
        let alice = Address::from_slice(&[0x11; 20]);
        e.fund_account(alice, U256::from(10u64).pow(U256::from(18u64)), 0);
        let h = B256::from([0xAB; 32]);
        e.submit_tx_unsigned(Transaction {
            from: alice,
            to: Some(Address::from_slice(&[0x22; 20])),
            value: U256::from(1u64),
            data: Bytes::new(),
            gas_limit: 21_000,
            gas_price: U256::from(2_000_000_000u64),
            nonce: 0,
            chain_id: Some(131071),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: Some(h),
            raw: None,
        })
        .unwrap();
        e.cache_raw_tx(h, vec![1, 2, 3]);
        for i in 0..(RAW_TX_CACHE_SOFT_CAP as u64 + 10) {
            let mut k = [0u8; 32];
            k[..8].copy_from_slice(&i.to_be_bytes());
            e.cache_raw_tx(B256::from(k), vec![0]);
        }
        assert_eq!(
            e.raw_tx_for(&h),
            Some(vec![1, 2, 3]),
            "pending tx keeps its envelope"
        );
        assert!(
            e.raw_tx_cache.len() <= RAW_TX_CACHE_SOFT_CAP,
            "still bounded"
        );
    }

    /// With the fee floor on, the producer and an importer end every block in
    /// the same state: the proposer's share of the base fee goes to the
    /// validator that led the height on both, including failover rounds
    /// (the weighted lottery in `consensus.proposer()` is not the leader).
    #[test]
    fn producer_and_importer_repair_the_market_at_the_same_height() {
        use crate::mersennet_orders::{MarketId, Side, TimeInForce};
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        let mut market = MarketId(0);
        for e in [&mut p, &mut a] {
            market = e
                .orders
                .state
                .add_market("MRSN/USD", U256::from(1u64), U256::from(1u64));
            for (who, price) in [(0x0b, 1_650_000u64), (0x0c, 11_500), (0x0d, 1_000)] {
                e.orders.state.place_order(
                    Address::repeat_byte(who),
                    market,
                    Side::Buy,
                    U256::from(price),
                    U256::from(3u64),
                    TimeInForce::Gtc,
                );
            }
            e.orders
                .state
                .accounts
                .entry(Address::repeat_byte(0x0e))
                .or_default()
                .positions
                .insert(
                    market,
                    crate::mersennet_orders::Position {
                        size: -20,
                        entry_price: U256::from(1_650_093u64),
                        realized_pnl: 0,
                    },
                );
            e.set_market_repair(Some((3, market.0, 11_500)));
        }
        for _ in 0..4 {
            let block = produce_as_leader(&mut p, 0);
            a.import_block(block.clone());
            assert_eq!(a.latest_height(), block.number);
        }
        for e in [&p, &a] {
            let book = e.orders.state.order_book(market).unwrap();
            assert_eq!(book.bids.len(), 1, "only the in-band bid is left");
            assert_eq!(
                e.orders.state.accounts[&Address::repeat_byte(0x0e)].positions[&market].entry_price,
                U256::from(11_500u64)
            );
            assert_eq!(
                e.orders.state.markets[&market].last_price,
                U256::from(11_500u64)
            );
        }
    }

    #[test]
    fn nodes_apart_by_keeper_credit_and_bad_debt_agree_after_the_rejoin_window() {
        let keeper = Address::repeat_byte(0x2b);
        let window = ((3, 6), keeper, U256::from(20_497u64), U256::from(26u64));
        let mut p = with_validators(engine());
        let mut b = with_validators(engine());
        let mut late = with_validators(engine());
        for (e, apart) in [(&mut p, 0u64), (&mut b, 26), (&mut late, 26)] {
            e.orders.state.bad_debt = U256::from(2_885_825 + apart);
            e.orders
                .state
                .deposit_collateral(keeper, U256::from(20_497 + apart));
        }
        p.set_rejoin(Some(window));
        b.set_rejoin(Some(window));
        late.set_rejoin(None);
        for height in 1..=8u64 {
            let block = produce_as_leader(&mut p, 0);
            if height == 5 {
                late.set_rejoin(Some(window)); // upgraded halfway through the window
            }
            for e in [&mut b, &mut late] {
                e.import_block(block.clone());
                assert_eq!(e.latest_height(), block.number);
            }
            if height == 2 {
                assert_eq!(
                    b.orders.state.bad_debt,
                    U256::from(2_885_851u64),
                    "not before the window"
                );
            }
        }
        for e in [&p, &b, &late] {
            assert_eq!(e.orders.state.bad_debt, U256::from(2_885_825u64));
            assert_eq!(
                e.orders.state.accounts[&keeper].collateral,
                U256::from(20_497u64)
            );
        }
        let root = p.evm.state.compute_state_root();
        assert_eq!(b.evm.state.compute_state_root(), root, "one state again");
        assert_eq!(
            late.evm.state.compute_state_root(),
            root,
            "a late upgrade too"
        );
    }

    #[test]
    fn producer_and_importer_stop_counting_the_free_token_at_the_same_height() {
        let token = Address::repeat_byte(0x77);
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        for e in [&mut p, &mut a] {
            e.register_collateral_asset(
                token,
                9_000,
                U256::from(1u64),
                U256::from(1u64),
                U256::from(3u64),
            );
            e.set_free_token_off(Some((3, token)));
        }
        for height in 1..=4u64 {
            let block = produce_as_leader(&mut p, 0);
            a.import_block(block.clone());
            assert_eq!(a.latest_height(), block.number);
            let weight = |e: &Engine| e.orders.state.collateral_assets[&token].weight_bps;
            let expected = if height < 3 { 9_000 } else { 0 };
            assert_eq!(
                (weight(&p), weight(&a)),
                (expected, expected),
                "at block {height}"
            );
        }
        assert_eq!(
            p.evm.state.compute_state_root(),
            a.evm.state.compute_state_root()
        );
    }

    #[test]
    fn the_free_token_switch_is_scheduled_on_chain_131071_only() {
        assert_eq!(engine().free_token_off, Some(FREE_TOKEN_OFF));
        assert_eq!(
            format!("{:#x}", FREE_TOKEN_OFF.1),
            "0xa44b23d1d0c0133da71dece399d5d5ade6dd22d1"
        );
        let dir = tempdir().unwrap();
        let other = Engine::new_with_backend(524287, dir.path().join("e"), "redb");
        assert_eq!(other.free_token_off, None);
    }

    #[test]
    fn the_rejoin_is_scheduled_on_chain_131071_only() {
        let testnet = engine();
        assert_eq!(
            testnet.rejoin,
            Some((
                REJOIN_WINDOW,
                REJOIN_KEEPER,
                U256::from(REJOIN_KEEPER_COLLATERAL),
                U256::from(REJOIN_APART)
            ))
        );
        assert_eq!(
            format!("{REJOIN_KEEPER:#x}"),
            "0x281985f1d7086c384340a527891d1506ea073049"
        );
        let dir = tempdir().unwrap();
        let other = Engine::new_with_backend(524287, dir.path().join("e"), "redb");
        assert_eq!(other.rejoin, None);
    }

    #[test]
    fn producer_and_importer_relist_the_market_at_the_mark_switch() {
        use crate::mersennet_orders::{MarketId, Side, TimeInForce};
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        let (long, short) = (Address::repeat_byte(0x0a), Address::repeat_byte(0x0b));
        let mut market = MarketId(0);
        for e in [&mut p, &mut a] {
            market = e
                .orders
                .state
                .add_market("ARB/USD", U256::from(1u64), U256::from(1u64));
            e.orders.state.price_scales.insert(market, 100);
            // Settlement live with collateral already in MRSN units, as on 131071.
            e.orders.state.settlement_height = 1;
            e.orders.state.units_migrated = true;
            e.orders.state.place_order(
                Address::repeat_byte(0x0c),
                market,
                Side::Buy,
                U256::from(9_990u64),
                U256::from(3u64),
                TimeInForce::Gtc,
            );
            for (who, size) in [(long, 10i128), (short, -10)] {
                let acc = e.orders.state.accounts.entry(who).or_default();
                acc.collateral = U256::from(1_000u64);
                acc.positions.insert(
                    market,
                    crate::mersennet_orders::Position {
                        size,
                        entry_price: U256::from(10_000u64),
                        realized_pnl: 0,
                    },
                );
            }
            e.orders.state.markets.get_mut(&market).unwrap().last_price = U256::from(10_500u64);
            e.set_mark_price_height(Some(3));
            e.set_market_relist(Some((market.0, 10_000)));
        }
        for _ in 0..2 {
            let block = produce_as_leader(&mut p, 0);
            a.import_block(block.clone());
        }
        assert_eq!(
            p.orders.state.price_scale(market),
            100,
            "nothing before the switch"
        );
        for _ in 0..2 {
            let block = produce_as_leader(&mut p, 0);
            a.import_block(block.clone());
            assert_eq!(a.latest_height(), block.number);
        }
        for e in [&p, &a] {
            let st = &e.orders.state;
            assert_eq!(st.price_scale(market), 10_000);
            assert!(
                st.order_book(market).unwrap().bids.is_empty(),
                "orders cancelled"
            );
            assert_eq!(st.markets[&market].last_price, U256::ZERO);
            // closed at the last trade, $105: 10 × $5 each way
            assert_eq!(st.accounts[&long].collateral, U256::from(1_050u64));
            assert_eq!(st.accounts[&short].collateral, U256::from(950u64));
            assert_eq!(st.accounts[&long].positions[&market].size, 0);
        }
        assert_eq!(
            p.evm.state.compute_state_root(),
            a.evm.state.compute_state_root()
        );
    }

    #[test]
    fn the_arb_relist_is_scheduled_on_chain_131071_only() {
        assert_eq!(engine().market_relist, Some(ARB_RELIST));
        assert_eq!(ARB_RELIST, (5, 10_000));
        let dir = tempdir().unwrap();
        let other = Engine::new_with_backend(524287, dir.path().join("e"), "redb");
        assert_eq!(other.market_relist, None);
    }

    #[test]
    fn the_mrsn_repair_is_scheduled_on_chain_131071_only() {
        let testnet = engine();
        assert_eq!(testnet.market_repair, Some(MRSN_REPAIR));
        let dir = tempdir().unwrap();
        let other = Engine::new_with_backend(524287, dir.path().join("e"), "redb");
        assert_eq!(other.market_repair, None);
    }

    #[test]
    fn import_audit_tells_proven_senders_from_unproven_ones() {
        // EIP-1559 transfer on chain 131071 (crypto::rlp_decode tests).
        const WALLET_TX: &str = "02f86d8301ffff80010782520894ff00000000000000000000000000000000000011880de0b6b3a764000080c080a0622575814887e044fea9579b9cfd6884ace1d4f2e10e2e9fab58a4df0a3c0e03a060d1356f86b663b4887ed464262d3f84548036147f4d71e8c772806bb7058fae";
        let mut e = engine();
        let raw = hex::decode(WALLET_TX).unwrap();
        let wallet = crate::crypto::decode_raw_signed_tx(&raw).unwrap().tx;
        assert_eq!(e.audit_tx_signature(&wallet), "no_envelope");
        e.cache_raw_tx(wallet.canonical_hash(), raw);
        assert_eq!(e.audit_tx_signature(&wallet), "envelope_ok");

        let mut forged = wallet.clone();
        forged.from = Address::repeat_byte(0x66);
        assert_eq!(e.audit_tx_signature(&forged), "envelope_mismatch");
        let mut unsigned = wallet.clone();
        unsigned.signature = None;
        assert_eq!(e.audit_tx_signature(&unsigned), "unsigned");

        let (key, alice) = crate::crypto::generate_keypair();
        let native = Transaction {
            from: alice,
            chain_id: Some(131071),
            gas_limit: 21_000,
            ..Default::default()
        };
        let native = crate::crypto::sign_transaction(&native, &key).tx;
        assert_eq!(e.audit_tx_signature(&native), "native_ok");
    }

    /// What a leader can do to a block it produced: change it and sign the
    /// new hash with its own key.
    fn reseal(e: &Engine, mut b: Block) -> Block {
        b.hash = e.derive_block_hash_with(&b, Address::ZERO);
        let key = keys()
            .into_iter()
            .find(|k| crate::crypto::address_from_signing_key(k) == b.proposer)
            .unwrap();
        b.proposer_sig = Some(crate::crypto::sign_block_proposal(b.number, b.hash, &key));
        b
    }

    #[test]
    fn from_the_switch_imports_require_every_sender_to_be_proven() {
        let (key, alice) = crate::crypto::generate_keypair();
        let victim = Address::repeat_byte(0x66);
        let one_mrsn = U256::from(10u64).pow(U256::from(18u64));
        let fresh = || {
            let mut e = with_validators(engine());
            e.set_signed_tx_height(Some(1));
            for who in [alice, victim] {
                e.fund_account(who, one_mrsn, 0);
            }
            e
        };
        let mut p = fresh();
        let tx = Transaction {
            from: alice,
            to: Some(Address::repeat_byte(0x22)),
            value: U256::from(1u64),
            gas_limit: 21_000,
            gas_price: U256::from(2_000_000_000u64),
            chain_id: Some(131071),
            ..Default::default()
        };
        p.submit_tx(crate::crypto::sign_transaction(&tx, &key).tx)
            .unwrap();
        let honest = produce_as_leader(&mut p, 0);
        assert_eq!(honest.transactions.len(), 1);

        let mut forged = honest.clone();
        forged.transactions[0].from = victim;
        let mut unsigned = honest.clone();
        unsigned.transactions[0].signature = None;
        let mut tampered = honest.clone();
        tampered.transactions[0].to = Some(victim);

        let mut a = fresh();
        for (what, bad) in [
            ("sender swapped by the leader", reseal(&a, forged)),
            ("signature dropped by the leader", reseal(&a, unsigned)),
            ("edited by a relay", tampered),
        ] {
            a.import_block(bad);
            assert_eq!(a.latest_height(), 0, "{what}: rejected");
        }
        a.import_block(honest.clone());
        assert_eq!(
            a.latest_height(),
            honest.number,
            "the intact block still imports"
        );
        assert_eq!(a.get_balance(victim).unwrap(), one_mrsn);
    }

    /// The network head a node believes in (whether it produces, takes
    /// checkpoints, resolves forks) moves only for an authentic block of its
    /// chain: unsigned, signed by a non-validator, edited after signing, or
    /// of another chain (validators keep their keys across a relaunch) leaves
    /// it where it was. On every chain.
    #[test]
    fn only_an_authentic_block_of_this_chain_raises_the_network_head() {
        let fresh = |chain: u64| {
            let dir = tempdir().unwrap();
            let sub = dir.path().join("engine");
            std::fs::create_dir_all(&sub).unwrap();
            let e = with_validators(Engine::new_with_backend(chain, sub, "redb"));
            std::mem::forget(dir);
            e
        };
        const FAR: u64 = 1_000_000;
        for (chain, other) in [(19_937, 131_071), (131_071, 19_937)] {
            let mut p = fresh(chain);
            let honest = produce_as_leader(&mut p, 0);
            let a = fresh(chain);
            let far = |mut b: Block| {
                b.number = FAR;
                b
            };

            let mut unsigned = reseal(&a, far(honest.clone()));
            unsigned.proposer_sig = None;

            let (stranger_key, stranger) = crate::crypto::generate_keypair();
            let mut by_stranger = far(honest.clone());
            by_stranger.proposer = stranger;
            by_stranger.coinbase = stranger;
            by_stranger.hash = a.derive_block_hash_with(&by_stranger, Address::ZERO);
            by_stranger.proposer_sig = Some(crate::crypto::sign_block_proposal(
                FAR,
                by_stranger.hash,
                &stranger_key,
            ));

            // A validator's real signature over a hash the contents do not give.
            let mut edited = reseal(&a, far(honest.clone()));
            edited.timestamp += 1;

            let mut of_other_chain = far(honest.clone());
            of_other_chain.chain_id = other;
            let of_other_chain = reseal(&a, of_other_chain);

            for (what, bad) in [
                ("an unsigned block", unsigned),
                ("a block signed by a non-validator", by_stranger),
                ("a block edited after signing", edited),
                ("a block of another chain", of_other_chain),
            ] {
                let mut a = fresh(chain);
                a.import_block(bad);
                assert_eq!(
                    a.highest_observed_height(),
                    0,
                    "chain {chain}: {what} is ignored"
                );
                assert!(
                    !a.is_behind_network(2),
                    "chain {chain}: {what} does not stop production"
                );
            }
            let mut a = fresh(chain);
            a.import_block(reseal(&a, far(honest.clone())));
            assert_eq!(
                a.highest_observed_height(),
                FAR,
                "chain {chain}: an authentic block counts"
            );
        }
    }

    #[test]
    fn from_the_switch_a_wallet_transaction_travels_with_its_envelope() {
        // EIP-1559 transfer on chain 131071 (crypto::rlp_decode tests).
        const WALLET_TX: &str = "02f86d8301ffff80010782520894ff00000000000000000000000000000000000011880de0b6b3a764000080c080a0622575814887e044fea9579b9cfd6884ace1d4f2e10e2e9fab58a4df0a3c0e03a060d1356f86b663b4887ed464262d3f84548036147f4d71e8c772806bb7058fae";
        let wallet = crate::crypto::decode_raw_signed_tx(&hex::decode(WALLET_TX).unwrap())
            .unwrap()
            .tx;
        let fresh = || {
            let mut e = with_validators(engine());
            e.set_signed_tx_height(Some(1));
            for who in [wallet.from, Address::repeat_byte(0x66)] {
                e.fund_account(who, U256::from(10u64).pow(U256::from(19u64)), 0);
            }
            e
        };
        let mut p = fresh();
        p.submit_tx_unsigned(wallet.clone()).unwrap();
        let block = produce_as_leader(&mut p, 0);
        assert_eq!(block.transactions.len(), 1);
        assert!(block.transactions[0].raw.is_some());

        // The root commits to keccak(raw), so this keeps the block hash.
        let mut forged = block.clone();
        forged.transactions[0].from = Address::repeat_byte(0x66);
        let mut a = fresh();
        a.import_block(forged);
        assert_eq!(
            a.latest_height(),
            0,
            "a sender the envelope does not name is rejected"
        );
        a.import_block(block.clone());
        assert_eq!(a.latest_height(), block.number);
    }

    #[test]
    fn before_the_switch_blocks_import_as_they_always_have() {
        let alice = Address::from_slice(&[0x11; 20]);
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        a.set_signed_tx_height(Some(100));
        for e in [&mut p, &mut a] {
            e.fund_account(alice, U256::from(10u64).pow(U256::from(18u64)), 0);
        }
        let (bob, gas_price) = (
            Address::from_slice(&[0x22; 20]),
            U256::from(2_000_000_000u64),
        );
        p.transfer(alice, bob, U256::from(1u64), 21_000, gas_price, 0)
            .unwrap();
        let block = produce_as_leader(&mut p, 0);
        a.import_block(block.clone());
        assert_eq!(a.latest_height(), block.number);
    }

    #[test]
    fn from_the_switch_the_producer_leaves_out_what_it_cannot_prove() {
        let (key, alice) = crate::crypto::generate_keypair();
        let carol = Address::from_slice(&[0x33; 20]);
        let mut p = with_validators(engine());
        p.set_signed_tx_height(Some(1));
        for who in [alice, carol] {
            p.fund_account(who, U256::from(10u64).pow(U256::from(18u64)), 0);
        }
        let (bob, gas_price) = (
            Address::from_slice(&[0x22; 20]),
            U256::from(2_000_000_000u64),
        );
        p.transfer(carol, bob, U256::from(1u64), 21_000, gas_price, 0)
            .unwrap();
        let tx = Transaction {
            from: alice,
            to: Some(bob),
            value: U256::from(1u64),
            gas_limit: 21_000,
            gas_price,
            chain_id: Some(131071),
            ..Default::default()
        };
        p.submit_tx(crate::crypto::sign_transaction(&tx, &key).tx)
            .unwrap();
        let block = produce_as_leader(&mut p, 0);
        assert_eq!(block.transactions.len(), 1);
        assert_eq!(block.transactions[0].from, alice);
    }

    #[test]
    fn import_audit_does_not_reject_anything() {
        let alice = Address::from_slice(&[0x11; 20]);
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        for e in [&mut p, &mut a] {
            e.fund_account(alice, U256::from(10u64).pow(U256::from(18u64)), 0);
        }
        p.transfer(
            alice,
            Address::from_slice(&[0x22; 20]),
            U256::from(1u64),
            21_000,
            U256::from(2_000_000_000u64),
            0,
        )
        .unwrap();
        let block = produce_as_leader(&mut p, 0);
        assert!(block.transactions[0].signature.is_none());
        a.import_block(block.clone());
        assert_eq!(a.latest_height(), block.number);
    }

    #[test]
    fn importer_activates_privacy_at_the_scheduled_height() {
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        for e in [&mut p, &mut a] {
            e.set_privacy_activation_height(3);
        }
        for _ in 0..5 {
            let block = produce_as_leader(&mut p, 0);
            a.import_block(block.clone());
            assert_eq!(a.latest_height(), block.number, "imported {}", block.number);
            assert_eq!(
                a.privacy_mode_activated(),
                p.privacy_mode_activated(),
                "block {}",
                block.number
            );
        }
        assert!(a.privacy_mode_activated());
    }

    #[test]
    fn producer_and_importer_agree_on_the_fee_split() {
        let alice = Address::from_slice(&[0x11; 20]);
        let bob = Address::from_slice(&[0x22; 20]);
        let treasury = Address::from_slice(&[0x77; 20]);
        let mut p = with_validators(engine());
        let mut a = with_validators(engine());
        for e in [&mut p, &mut a] {
            e.set_fee_floor_params(1, 1_000_000_000, 5_000, 2_500, Some(treasury));
            e.fund_account(alice, U256::from(10u64).pow(U256::from(18u64)), 0);
        }
        for (nonce, round) in [0u64, 1, 0, 2, 3, 1, 0, 2].into_iter().enumerate() {
            p.transfer(
                alice,
                bob,
                U256::from(1_000u64),
                21_000,
                U256::from(2_000_000_000u64),
                nonce as u64,
            )
            .unwrap();
            let block = produce_as_leader(&mut p, round);
            assert!(
                block.gas_used > 0,
                "block {} collects a base fee",
                block.number
            );
            a.import_block(block.clone());
            assert_eq!(a.latest_height(), block.number, "imported {}", block.number);
            assert_eq!(
                a.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "block {} (round {round}): importer and producer differ",
                block.number
            );
            assert_eq!(
                a.get_balance(block.proposer).unwrap(),
                p.get_balance(block.proposer).unwrap(),
                "proposer share of block {}",
                block.number
            );
        }
        assert!(
            !p.get_balance(treasury).unwrap().is_zero(),
            "the treasury was paid"
        );
    }

    /// Two nodes produce different blocks at height 1 (different coinbase).
    /// Node A applied its own; finality (3 of 4 validators) lands on B's block:
    /// A must roll back and adopt B's block and state.
    #[test]
    fn finality_on_a_different_hash_reorgs_the_local_block() {
        let vals = validators();
        let alice = Address::from_slice(&[0x11; 20]);
        let bob = Address::from_slice(&[0x22; 20]);
        let carol = Address::from_slice(&[0x33; 20]);
        let mut a = with_validators(engine());
        let mut b = with_validators(engine());
        for e in [&mut a, &mut b] {
            e.fund_account(alice, U256::from(2_000_000u64), 0);
        }
        // A's block pays bob; B's block pays carol — same height, different
        // blocks, different resulting states. A proposes at round 0, B is
        // the round-1 leader (a leader-timeout race, as in production).
        a.transfer(
            alice,
            bob,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        b.transfer(
            alice,
            carol,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        let block_a = produce_as_leader(&mut a, 0);
        let block_b = produce_as_leader(&mut b, 1);
        assert_eq!(block_a.number, 1);
        assert_eq!(block_b.number, 1);
        assert_ne!(block_a.hash, block_b.hash);
        assert_eq!(a.latest_height(), 1);
        assert_eq!(a.get_balance(bob).unwrap(), U256::from(1_000u64));
        assert_eq!(a.get_balance(carol).unwrap(), U256::ZERO);
        let root_b = b.evm.state.compute_state_root();
        assert_ne!(
            a.evm.state.compute_state_root(),
            root_b,
            "the two branches differ in state"
        );

        // A hears B's competing proposal for a height it already holds.
        a.import_block(block_b.clone());
        assert_eq!(
            a.block_by_number(1).unwrap().hash,
            block_a.hash,
            "competitor is remembered, not applied"
        );

        // Finality: three validators vote for B's block.
        for v in vals.iter().take(3) {
            a.record_finality_vote(1, block_b.hash, *v);
        }
        assert_eq!(a.finalized_hash(1), Some(block_b.hash));

        // A rolled back and re-applied the canonical block: bob's payment is
        // undone, carol's applied, state identical to the canonical producer.
        assert_eq!(
            a.latest_height(),
            1,
            "back at height 1 on the canonical block"
        );
        assert_eq!(
            a.block_by_number(1).unwrap().hash,
            block_b.hash,
            "local head is now the finalized block"
        );
        assert_eq!(
            a.get_balance(bob).unwrap(),
            U256::ZERO,
            "orphaned branch undone"
        );
        assert_eq!(
            a.get_balance(carol).unwrap(),
            U256::from(1_000u64),
            "canonical branch applied"
        );
        // Compare with an importer that never saw the orphan: the reorged
        // node must end in exactly the state a clean follower has.
        let mut c = with_validators(engine());
        c.fund_account(alice, U256::from(2_000_000u64), 0);
        c.import_block(block_b.clone());
        assert_eq!(c.block_by_number(1).unwrap().hash, block_b.hash);
        assert_eq!(
            a.evm.state.compute_state_root(),
            c.evm.state.compute_state_root(),
            "reorged node matches a clean follower"
        );
        assert_eq!(
            a.evm.state.compute_state_root(),
            root_b,
            "and the canonical producer"
        );
        assert_eq!(a.block_number, 2);
        // The orphaned block's transaction went back to the mempool (same
        // nonce as carol's transfer, so it is rejected once that is applied).
        assert!(a.mempool_queued_count() <= 1);
    }

    /// Votes can arrive before the block they finalize. Once a height is
    /// finalized the node must not produce a competing block for it.
    #[test]
    fn no_production_for_an_already_finalized_height() {
        let vals = validators();
        let mut a = with_validators(engine());
        a.set_local_validator(vals[0]);
        let canonical = B256::from([7u8; 32]);
        for v in vals.iter().take(3) {
            a.record_finality_vote(1, canonical, *v);
        }
        assert_eq!(a.finalized_hash(1), Some(canonical));
        assert_eq!(a.latest_height(), 0, "we never saw the block itself");
        let err = a
            .execute_block()
            .expect_err("must refuse to produce height 1");
        assert!(err.to_string().contains("already finalized"), "{err}");
        assert_eq!(a.latest_height(), 0);
    }

    /// A validator that voted on a fork and then healed onto the canonical
    /// branch votes again for the same height with the canonical hash. That
    /// is not equivocation: nothing is slashed, and the canonical vote
    /// supersedes the stale one so the quorum can still complete.
    #[test]
    fn heal_then_vote_produces_no_evidence_and_supersedes() {
        let vals = validators();
        let mut a = with_validators(engine());
        let block_a = produce_as_leader(&mut a, 0);
        let fork = B256::from([0xAAu8; 32]);
        // vals[1] voted for a fork block first (as seen by us), then for ours.
        a.record_finality_vote(1, fork, vals[1]);
        let stake_before: Vec<_> = a.consensus.validators().iter().map(|v| v.stake).collect();
        a.record_finality_vote(1, block_a.hash, vals[1]);
        assert_eq!(
            a.consensus.pending_slash_count(),
            0,
            "no slash from gossip-observed votes"
        );
        assert_eq!(a.finalized_hash(1), None);
        // Two more votes for our block: the superseded vote counts toward quorum.
        a.record_finality_vote(1, block_a.hash, vals[0]);
        let finalized = a.record_finality_vote(1, block_a.hash, vals[2]);
        assert!(finalized, "3 of 4 equal stakes reach the 2/3 quorum");
        assert_eq!(a.finalized_hash(1), Some(block_a.hash));
        let stake_after: Vec<_> = a.consensus.validators().iter().map(|v| v.stake).collect();
        assert_eq!(stake_before, stake_after, "stakes untouched");
    }

    /// A conflicting vote for a hash we do not hold does not replace the
    /// first vote and is not slashed either.
    #[test]
    fn conflicting_vote_for_unknown_hash_is_dropped_without_slashing() {
        let vals = validators();
        let mut a = with_validators(engine());
        let block_a = produce_as_leader(&mut a, 0);
        a.record_finality_vote(1, block_a.hash, vals[1]);
        let other = B256::from([0xBBu8; 32]);
        assert!(!a.record_finality_vote(1, other, vals[1]));
        assert_eq!(a.consensus.pending_slash_count(), 0);
        // The original vote still counts.
        a.record_finality_vote(1, block_a.hash, vals[0]);
        assert!(a.record_finality_vote(1, block_a.hash, vals[2]));
        assert_eq!(a.finalized_hash(1), Some(block_a.hash));
    }

    /// Finality on the block we already hold changes nothing.
    #[test]
    fn finality_on_our_own_block_is_a_no_op() {
        let vals = validators();
        let mut a = with_validators(engine());
        let block_a = produce_as_leader(&mut a, 0);
        let root = a.evm.state.compute_state_root();
        for v in vals.iter().take(3) {
            a.record_finality_vote(1, block_a.hash, *v);
        }
        assert_eq!(a.finalized_hash(1), Some(block_a.hash));
        assert_eq!(a.block_by_number(1).unwrap().hash, block_a.hash);
        assert_eq!(a.evm.state.compute_state_root(), root);
    }

    /// Produce the next block as a validator of `side` (the first failover
    /// round whose elected leader is on that side), like one half of a
    /// partitioned network.
    fn produce_on_side(e: &mut Engine, side: &[Address]) -> Block {
        let round = (0..MAX_LEADER_ROUND_WINDOW)
            .find(|r| {
                e.leader_for_height(e.block_number, *r)
                    .is_some_and(|l| side.contains(&l))
            })
            .expect("a leader on this side");
        // Each side stamps its blocks 100 s apart from the others (see
        // TEST_CLOCK_SKEW_SECS): a block's time is never below its parent's, so
        // only a whole-side offset keeps two branches built in the same second
        // from collapsing into identical blocks, however fast the machine is.
        let vals = validators();
        let skew = side
            .iter()
            .filter_map(|s| vals.iter().position(|v| v == s))
            .min()
            .unwrap_or(0) as u64
            * 100;
        super::TEST_CLOCK_SKEW_SECS.with(|c| c.set(skew));
        let b = produce_as_leader(e, round);
        super::TEST_CLOCK_SKEW_SECS.with(|c| c.set(0));
        b
    }

    /// A network split heals by itself when nothing finalized either side:
    /// two halves of the validator set build 30 and 60 blocks on their own
    /// branches (deeper than the 16 full checkpoints of old), then see each
    /// other's blocks. Both prefer the same branch (equal proposer stake, so
    /// the longer one): the shorter side rolls back to the fork point through
    /// a sparse checkpoint and its own blocks, applies the winner and ends on
    /// the winner's head and state; the longer side keeps its branch.
    #[test]
    fn a_split_deeper_than_the_old_window_heals_by_fork_choice() {
        // A sparse checkpoint below the fork point.
        deep_split_heals(40);
        // A young chain (or a node restarted just before the split): only
        // its first checkpoint lies below the fork point.
        deep_split_heals(12);
    }

    fn deep_split_heals(shared_blocks: usize) {
        let vals = validators();
        let (side_a, side_b) = (vec![vals[0], vals[1]], vec![vals[2], vals[3]]);
        let alice = Address::from_slice(&[0x11; 20]);
        let (bob, carol) = (
            Address::from_slice(&[0x22; 20]),
            Address::from_slice(&[0x33; 20]),
        );
        let mut a = with_validators(engine());
        let mut b = with_validators(engine());
        for e in [&mut a, &mut b] {
            e.fund_account(alice, U256::from(10_000_000u64), 0);
        }
        for _ in 0..shared_blocks {
            let blk = produce_as_leader(&mut a, 0);
            b.import_block(blk);
        }
        assert_eq!(b.latest_height(), a.latest_height());
        let fork_height = a.block_number;
        // The split: each side spends differently and builds alone.
        a.transfer(
            alice,
            bob,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        b.transfer(
            alice,
            carol,
            U256::from(2_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        let mut a_branch: Vec<Block> = (0..30).map(|_| produce_on_side(&mut a, &side_a)).collect();
        let mut b_branch: Vec<Block> = (0..30).map(|_| produce_on_side(&mut b, &side_b)).collect();
        assert_ne!(a_branch[0].hash, b_branch[0].hash);
        assert_eq!(a_branch[0].number, fork_height);
        // The longer branch (60 blocks against 30) is the one with the higher
        // hash where they part: only the length rule can pick it.
        let a_longer = a_branch[0].hash > b_branch[0].hash;
        if a_longer {
            a_branch.extend((0..30).map(|_| produce_on_side(&mut a, &side_a)));
        } else {
            b_branch.extend((0..30).map(|_| produce_on_side(&mut b, &side_b)));
        }
        let (paid, unpaid, amount) = if a_longer {
            (bob, carol, 1_000u64)
        } else {
            (carol, bob, 2_000u64)
        };
        let (long, short, long_branch, short_branch) = if a_longer {
            (&mut a, &mut b, &a_branch, &b_branch)
        } else {
            (&mut b, &mut a, &b_branch, &a_branch)
        };
        // Healed: each side receives the other's blocks.
        for blk in long_branch {
            short.import_block(blk.clone());
        }
        for blk in short_branch {
            long.import_block(blk.clone());
        }
        let grace = std::time::Duration::ZERO;
        assert_eq!(
            long.resolve_unfinalized_split(grace),
            None,
            "the longer side keeps its branch"
        );
        let switched = short
            .resolve_unfinalized_split(grace)
            .expect("the shorter side switches");
        assert_eq!(
            switched,
            (fork_height, short_branch[0].hash, long_branch[0].hash)
        );
        assert_eq!(short.latest_height(), long.latest_height());
        assert_eq!(
            short.block_by_number(short.latest_height()).unwrap().hash,
            long_branch[59].hash
        );
        assert_eq!(
            short.evm.state.compute_state_root(),
            long.evm.state.compute_state_root()
        );
        assert_eq!(short.get_balance(paid).unwrap(), U256::from(amount));
        assert_eq!(
            short.get_balance(unpaid).unwrap(),
            U256::ZERO,
            "the losing branch's transfer is undone"
        );
        // Nothing left to resolve on either side; the next block extends both.
        assert_eq!(short.resolve_unfinalized_split(grace), None);
        let next = produce_on_side(long, if a_longer { &side_a } else { &side_b });
        short.import_block(next.clone());
        assert_eq!(
            short.block_by_number(next.number).map(|x| x.hash),
            Some(next.hash)
        );
    }

    /// Finality on the other branch reaches a node of the losing side, which
    /// is behind the network head and holds the winner's blocks as
    /// competitors: it rolls back once, to where the finalized branch joins
    /// its own (finality covers every ancestor), and ends on the winner's
    /// head and state without asking for a heal.
    #[test]
    fn finality_on_the_other_branch_rolls_back_to_the_fork_point_at_once() {
        // A sparse checkpoint below the fork, and a young chain where only
        // the oldest one is (the 6-node split test forked at block 21).
        finality_on_the_other_branch_crosses(40);
        finality_on_the_other_branch_crosses(12);
    }

    fn finality_on_the_other_branch_crosses(shared_blocks: usize) {
        let vals = validators();
        let (side_a, side_b) = (vec![vals[0], vals[1]], vec![vals[2], vals[3]]);
        let mut a = with_validators(engine());
        let mut b = with_validators(engine());
        for _ in 0..shared_blocks {
            let blk = produce_as_leader(&mut a, 0);
            b.import_block(blk);
        }
        let fork_height = a.block_number;
        let _: Vec<Block> = (0..30).map(|_| produce_on_side(&mut a, &side_a)).collect();
        let b_branch: Vec<Block> = (0..60).map(|_| produce_on_side(&mut b, &side_b)).collect();
        // The winner's blocks arrive (competitors below our head, the rest
        // buffered); nothing switches by fork choice here.
        for blk in &b_branch {
            a.import_block(blk.clone());
        }
        assert!(a.block_by_number(fork_height).is_some());
        assert_ne!(
            a.block_by_number(fork_height).map(|x| x.hash),
            Some(b_branch[0].hash)
        );
        // The network finalizes the winner's block at our next height (the
        // certificate path records it); its delivery takes us across.
        let next = b_branch[30].clone();
        assert_eq!(next.number, a.block_number);
        a.finalized_heights.insert(next.number, next.hash);
        a.import_block(next);
        assert_eq!(a.latest_height(), b.latest_height());
        assert_eq!(
            a.block_by_number(a.latest_height()).unwrap().hash,
            b_branch[59].hash
        );
        assert_eq!(
            a.evm.state.compute_state_root(),
            b.evm.state.compute_state_root()
        );
        for blk in &b_branch[..30] {
            assert_eq!(
                a.finalized_hash(blk.number),
                Some(blk.hash),
                "ancestors finalized"
            );
        }
        assert!(!a.needs_heal(0));
    }

    /// A node far down a branch the network did not finalize (the fork is
    /// below its window) has asked for a heal. Finality on the other branch
    /// then arrives where it holds only the top of that branch: the rollback
    /// it can take is a step, not back onto the finalized chain, and must not
    /// withdraw the heal (the 15-minute split test rolled back and forth
    /// thousands of times instead).
    #[test]
    fn a_partial_rollback_toward_finality_keeps_the_heal_asked_for() {
        let vals = validators();
        let (side_a, side_b) = (vec![vals[0], vals[1]], vec![vals[2], vals[3]]);
        let mut a = with_validators(engine());
        let mut b = with_validators(engine());
        for _ in 0..10 {
            let blk = produce_as_leader(&mut a, 0);
            b.import_block(blk);
        }
        let deep = ROLLBACK_WINDOW as usize + 40;
        for _ in 0..deep {
            produce_on_side(&mut a, &side_a);
        }
        let b_branch: Vec<Block> = (0..deep + 1)
            .map(|_| produce_on_side(&mut b, &side_b))
            .collect();
        // Only the top of the other branch is known here (above 200).
        for blk in b_branch.iter().filter(|x| x.number > 200) {
            a.import_block(blk.clone());
        }
        a.mark_unrecoverable();
        let next = b_branch
            .iter()
            .find(|x| x.number == a.block_number)
            .unwrap()
            .clone();
        a.finalized_heights.insert(next.number, next.hash);
        a.import_block(next);
        assert!(
            a.block_number <= 201,
            "took the step down: {}",
            a.block_number
        );
        assert!(a.needs_heal(0), "the heal asked for stands");
    }

    /// Two rollbacks in a row from the same sparse checkpoint, on a node
    /// behind the network head (which takes only the sparse checkpoints when
    /// it re-applies blocks): the second still finds the base.
    #[test]
    fn a_second_rollback_still_finds_the_sparse_checkpoint() {
        let mut a = with_validators(engine());
        let mut reference = with_validators(engine());
        let mut roots = Vec::new();
        for _ in 0..70 {
            let blk = produce_as_leader(&mut a, 0);
            reference.import_block(blk);
            roots.push((
                reference.block_number,
                reference.evm.state.compute_state_root(),
            ));
        }
        let root_before = |h: u64| {
            roots
                .iter()
                .find(|(n, _)| *n == h)
                .map(|(_, r)| *r)
                .unwrap()
        };
        a.highest_observed_height = a.latest_height() + 100;
        // Below the first stride height: only the oldest checkpoint (1) is
        // below, and the replay from it re-takes none.
        assert!(a.rollback_to(31));
        assert_eq!(a.block_number, 31);
        assert_eq!(a.evm.state.compute_state_root(), root_before(31));
        assert!(
            a.rollback_to(20),
            "the base checkpoint survived the first rollback"
        );
        assert_eq!(a.block_number, 20);
        assert_eq!(a.evm.state.compute_state_root(), root_before(20));
    }

    /// Two branches that part below the rollback window. Equal halves: no
    /// side may heal on length or hash (both see only part of each branch,
    /// and both healing would take the whole network down), so neither asks.
    /// A branch proposed by clearly more stake: the other side asks.
    #[test]
    fn beyond_the_window_only_the_outweighed_side_asks_for_a_heal() {
        let vals = validators();
        for (theirs_side, expect_heal) in [
            (vec![vals[2], vals[3]], false),
            (vec![vals[1], vals[2], vals[3]], true),
        ] {
            let mut a = with_validators(engine());
            let mut b = with_validators(engine());
            for _ in 0..10 {
                let blk = produce_as_leader(&mut a, 0);
                b.import_block(blk);
            }
            let deep = ROLLBACK_WINDOW as usize + 40;
            let side_a = [vals[0]];
            let side_a: &[Address] = if expect_heal {
                &side_a
            } else {
                &[vals[0], vals[1]]
            };
            for _ in 0..deep {
                produce_on_side(&mut a, side_a);
            }
            let b_branch: Vec<Block> = (0..deep + 5)
                .map(|_| produce_on_side(&mut b, &theirs_side))
                .collect();
            for blk in &b_branch {
                a.import_block(blk.clone());
            }
            let grace = std::time::Duration::ZERO;
            for _ in 0..3 {
                assert_eq!(a.resolve_unfinalized_split(grace), None);
            }
            assert_eq!(a.needs_heal(0), expect_heal, "other side {theirs_side:?}");
        }
    }

    /// Equal proposer stake and equal length: the lower hash at the fork point
    /// wins on both sides, whichever branch each holds.
    #[test]
    fn equal_branches_are_settled_by_the_lower_hash_on_both_sides() {
        let vals = validators();
        let (side_a, side_b) = (vec![vals[0], vals[1]], vec![vals[2], vals[3]]);
        let mut a = with_validators(engine());
        let mut b = with_validators(engine());
        for _ in 0..40 {
            let blk = produce_as_leader(&mut a, 0);
            b.import_block(blk);
        }
        let a_branch: Vec<Block> = (0..20).map(|_| produce_on_side(&mut a, &side_a)).collect();
        let b_branch: Vec<Block> = (0..20).map(|_| produce_on_side(&mut b, &side_b)).collect();
        for blk in &b_branch {
            a.import_block(blk.clone());
        }
        for blk in &a_branch {
            b.import_block(blk.clone());
        }
        let grace = std::time::Duration::ZERO;
        let ra = a.resolve_unfinalized_split(grace);
        let rb = b.resolve_unfinalized_split(grace);
        assert!(ra.is_some() != rb.is_some(), "exactly one side switches");
        let winner = if a_branch[0].hash < b_branch[0].hash {
            &a_branch
        } else {
            &b_branch
        };
        for e in [&a, &b] {
            assert_eq!(
                e.block_by_number(e.latest_height()).unwrap().hash,
                winner[19].hash
            );
        }
        assert_eq!(
            a.evm.state.compute_state_root(),
            b.evm.state.compute_state_root()
        );
    }

    /// A lone validator's private branch, however long, does not outweigh a
    /// branch proposed by more stake.
    #[test]
    fn a_long_branch_of_one_proposer_loses_to_more_proposer_stake() {
        let vals = validators();
        let mut a = with_validators(engine());
        let mut lone = with_validators(engine());
        for _ in 0..40 {
            let blk = produce_as_leader(&mut a, 0);
            lone.import_block(blk);
        }
        let honest: Vec<Block> = (0..6)
            .map(|_| produce_on_side(&mut a, &[vals[0], vals[1], vals[2]]))
            .collect();
        let private: Vec<Block> = (0..40)
            .map(|_| produce_on_side(&mut lone, &[vals[3]]))
            .collect();
        for blk in &private {
            a.import_block(blk.clone());
        }
        assert_eq!(a.resolve_unfinalized_split(std::time::Duration::ZERO), None);
        assert_eq!(
            a.block_by_number(a.latest_height()).unwrap().hash,
            honest[5].hash
        );
    }

    /// A conflict deeper than the checkpoint window is reported, not applied.
    #[test]
    fn conflict_beyond_reorg_depth_is_left_to_the_heal_path() {
        let vals = validators();
        let mut a = with_validators(engine());
        let first = produce_as_leader(&mut a, 0);
        for _ in 0..(ROLLBACK_WINDOW + 2) {
            produce_as_leader(&mut a, 0);
        }
        let other = B256::from([9u8; 32]);
        for v in vals.iter().take(3) {
            a.record_finality_vote(first.number, other, *v);
        }
        // Too deep: our block at height 1 stays, chain untouched.
        assert_eq!(a.block_by_number(1).unwrap().hash, first.hash);
        assert_eq!(a.latest_height(), ROLLBACK_WINDOW + 3);
    }

    /// A validator that missed the network's blocks built its own at heights
    /// the network had already filled, then receives a finalized block whose
    /// parent is not its head (30 Sep: 2,007,638–9 built locally, stuck at
    /// 2,007,640). It rolls its blocks back one height per canonical parent
    /// and ends on the canonical chain with the canonical state.
    #[test]
    fn a_finalized_block_on_another_parent_rolls_back_our_own_blocks() {
        let vals = validators();
        let alice = Address::from_slice(&[0x11; 20]);
        let bob = Address::from_slice(&[0x22; 20]);
        let carol = Address::from_slice(&[0x33; 20]);
        let mut me = with_validators(engine());
        let mut net = with_validators(engine());
        for e in [&mut me, &mut net] {
            e.fund_account(alice, U256::from(2_000_000u64), 0);
        }
        me.transfer(
            alice,
            bob,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        let ours1 = produce_as_leader(&mut me, 1);
        let ours2 = produce_as_leader(&mut me, 0);
        net.transfer(
            alice,
            carol,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        let canon1 = produce_as_leader(&mut net, 0);
        let canon2 = produce_as_leader(&mut net, 0);
        let canon3 = produce_as_leader(&mut net, 0);
        assert_ne!(ours1.hash, canon1.hash);
        assert_ne!(ours2.hash, canon2.hash);

        for v in vals.iter().take(3) {
            me.record_finality_vote(3, canon3.hash, *v);
        }
        me.import_block(canon3.clone());
        assert_eq!(me.latest_height(), 1, "our block 2 rolled back");
        assert_eq!(me.block_by_number(1).unwrap().hash, ours1.hash);
        assert_eq!(
            me.finalized_hash(2),
            Some(canon2.hash),
            "the parent is final too"
        );

        // Block-sync backfills the canonical parents.
        me.import_block(canon2.clone());
        assert_eq!(me.latest_height(), 0, "our block 1 rolled back too");
        me.import_block(canon1.clone());
        assert_eq!(
            me.latest_height(),
            3,
            "canonical 1-3 applied from the buffer"
        );
        for (h, c) in [(1u64, &canon1), (2, &canon2), (3, &canon3)] {
            assert_eq!(me.block_by_number(h).unwrap().hash, c.hash, "height {h}");
        }
        assert_eq!(
            me.get_balance(bob).unwrap(),
            U256::ZERO,
            "our transfer undone"
        );
        assert_eq!(me.get_balance(carol).unwrap(), U256::from(1_000u64));
        assert_eq!(
            me.evm.state.compute_state_root(),
            net.evm.state.compute_state_root(),
            "same state as the network"
        );
    }

    /// Only the hash is finalized and blocks arrive with the hash they claim: a
    /// block carrying the finalized hash with a different parent must not roll
    /// anything back.
    #[test]
    fn a_forged_parent_on_a_finalized_hash_rolls_nothing_back() {
        let vals = validators();
        let mut me = with_validators(engine());
        let mut net = with_validators(engine());
        let canon1 = produce_as_leader(&mut net, 0);
        let canon2 = produce_as_leader(&mut net, 0);
        me.import_block(canon1.clone());
        assert_eq!(me.latest_height(), 1);
        for v in vals.iter().take(3) {
            me.record_finality_vote(2, canon2.hash, *v);
        }
        let mut forged = canon2.clone();
        forged.parent_hash = B256::from([0xEEu8; 32]);
        me.import_block(forged);
        assert_eq!(me.latest_height(), 1, "nothing rolled back");
        assert_eq!(me.block_by_number(1).unwrap().hash, canon1.hash);
        assert_eq!(
            me.finalized_hash(1),
            None,
            "the forged parent was not trusted"
        );
        me.import_block(canon2.clone());
        assert_eq!(me.latest_height(), 2, "the real block still applies");
        assert_eq!(me.block_by_number(2).unwrap().hash, canon2.hash);
    }

    /// The rollback above trusts a finalized block's parent only if the hash
    /// re-derives from the header, so produced blocks must pass that check.
    #[test]
    fn produced_blocks_commit_to_their_hash() {
        let alice = Address::from_slice(&[0x11; 20]);
        let bob = Address::from_slice(&[0x22; 20]);
        let mut p = with_validators(engine());
        p.fund_account(alice, U256::from(2_000_000u64), 0);
        p.transfer(
            alice,
            bob,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
        let with_tx = produce_as_leader(&mut p, 0);
        let empty = produce_as_leader(&mut p, 0);
        assert!(!with_tx.transactions.is_empty() && !with_tx.receipts.is_empty());
        let other = with_validators(engine());
        assert!(other.header_commits_to_hash(&with_tx));
        assert!(other.header_commits_to_hash(&empty));
        let mut tampered = with_tx.clone();
        tampered.timestamp += 1;
        assert!(!other.header_commits_to_hash(&tampered));
    }
    #[test]
    fn producer_and_importer_move_the_marks_together() {
        let fresh = || {
            let mut e = with_validators(engine());
            e.set_mark_price_height(Some(1));
            let m = e
                .orders
                .state
                .add_market("TST/USD", U256::from(1u64), U256::from(1u64));
            e.orders.state.markets.get_mut(&m).unwrap().last_price = U256::from(10_000u64);
            (e, m)
        };
        let ((mut p, m), (mut a, _)) = (fresh(), fresh());
        for height in 1..=3u64 {
            if height == 2 {
                for e in [&mut p, &mut a] {
                    e.orders.state.markets.get_mut(&m).unwrap().last_price = U256::from(20_000u64);
                }
            }
            let block = produce_as_leader(&mut p, 0);
            a.import_block(block.clone());
            assert_eq!(a.latest_height(), height);
            assert_eq!(a.orders.state.marks, p.orders.state.marks, "block {height}");
        }
        assert_eq!(
            p.orders.state.marks[&m].mark,
            U256::from(10_404u64),
            "2% a block"
        );
        assert_eq!(
            a.evm.state.compute_state_root(),
            p.evm.state.compute_state_root()
        );
    }

    /// Two funded senders with fixed keys, so separate engines build and
    /// check the same history.
    fn sender_keys() -> [k256::ecdsa::SigningKey; 2] {
        [0x51u8, 0x52].map(|b| k256::ecdsa::SigningKey::from_bytes(&[b; 32].into()).unwrap())
    }

    /// A fresh node of a chain that enforces the block-hash check from block 1.
    fn signed_chain_node() -> Engine {
        let mut e = with_validators(engine());
        e.set_signed_tx_height(Some(1));
        for key in sender_keys() {
            e.fund_account(
                crate::crypto::address_from_signing_key(&key),
                U256::from(10u64).pow(U256::from(18u64)),
                0,
            );
        }
        e
    }

    fn signed_transfer(key: &k256::ecdsa::SigningKey, nonce: u64) -> Transaction {
        let tx = Transaction {
            from: crate::crypto::address_from_signing_key(key),
            to: Some(Address::repeat_byte(0x22)),
            value: U256::from(1u64),
            gas_limit: 21_000,
            gas_price: U256::from(2_000_000_000u64),
            nonce,
            chain_id: Some(131071),
            ..Default::default()
        };
        crate::crypto::sign_transaction(&tx, key).tx
    }

    /// A producer on an older build after a switch: same transactions, but a
    /// receipt that every up-to-date node re-executes differently, hashed
    /// into the block and signed.
    #[test]
    fn a_block_imported_with_receipts_it_rebuilds_differently_keeps_its_hash() {
        let [alice, _] = sender_keys();
        let mut p = signed_chain_node();
        p.submit_tx(signed_transfer(&alice, 0)).unwrap();
        let honest = produce_as_leader(&mut p, 0);
        assert_eq!(honest.receipts.len(), 1);
        let mut old_build = honest.clone();
        old_build.receipts[0].output = Bytes::from(vec![0xAB]);
        let old_build = reseal(&p, old_build);
        let producer_root = Engine::compute_receipts_root(&old_build.receipts);

        let mut a = signed_chain_node();
        a.import_block(old_build.clone());
        assert_eq!(a.latest_height(), 1, "imported on its wire receipts");
        let stored = a.evm.state.load_block(1).unwrap().expect("stored");
        assert_eq!(
            stored.receipts[0].output, honest.receipts[0].output,
            "the node stores the receipts it re-executed"
        );
        assert_eq!(stored.producer_receipts_root, Some(producer_root));
        assert!(
            a.header_commits_to_hash(&stored),
            "the block loaded from storage re-derives its hash"
        );
        assert!(a.header_commits_to_hash(a.block_by_number(1).unwrap()));

        // Served as stored to a peer that syncs it.
        let mut b = signed_chain_node();
        b.import_block(stored);
        assert_eq!(b.latest_height(), 1, "the served copy imports");
        let served_on = b.evm.state.load_block(1).unwrap().unwrap();
        assert_eq!(served_on.producer_receipts_root, Some(producer_root));
        assert!(b.header_commits_to_hash(&served_on));

        // Blocks whose receipts re-derive the hash are stored as before.
        let mut c = signed_chain_node();
        c.import_block(honest);
        let plain = c.evm.state.load_block(1).unwrap().unwrap();
        assert_eq!(plain.producer_receipts_root, None);
        assert!(
            !String::from_utf8(serde_json::to_vec(&plain).unwrap())
                .unwrap()
                .contains("producer_receipts_root")
        );
    }

    /// `Block` as binaries built before `producer_receipts_root` define it
    /// (copied verbatim from release 93cd5c1, doc comments dropped).
    #[derive(Serialize, Deserialize)]
    struct OldBlock {
        pub number: u64,
        pub chain_id: u64,
        pub timestamp: u64,
        pub gas_limit: u64,
        pub gas_used: u64,
        pub base_fee: U256,
        pub coinbase: Address,
        pub hash: B256,
        #[serde(default)]
        pub parent_hash: B256,
        pub proposer: Address,
        pub finalized: bool,
        pub consensus: Finalization,
        pub unbonded: Vec<Unbonding>,
        pub applied_validator_changes: Vec<ValidatorChange>,
        pub slashes: Vec<Slashing>,
        pub finality_rounds: Vec<RoundResult>,
        pub slashing_evidence: Vec<SlashingEvidence>,
        pub rewards: Vec<Reward>,
        pub total_reward: U256,
        pub burned_reward: U256,
        pub state_root: B256,
        pub transactions: Vec<Transaction>,
        pub receipts: Vec<Receipt>,
        pub bridge_orders_to_evm: Vec<BridgeMessage>,
        pub bridge_evm_to_orders: Vec<BridgeMessage>,
        pub domain_events: Vec<DomainEvent>,
        #[serde(default)]
        pub shielded_state_root: B256,
        #[serde(default)]
        pub nullifier_root: B256,
        #[serde(default)]
        pub shielded_event_root: B256,
        #[serde(default)]
        pub state_proof: Option<crate::zk_proofs::StateTransitionProof>,
        #[serde(default)]
        pub proposer_sig: Option<(U256, U256, u64)>,
    }

    /// Stored blocks are JSON in both backends, and snapshots are copies of
    /// the store: an older binary must read what this one writes, and the
    /// other way round.
    #[test]
    fn old_and_new_binaries_read_each_others_stored_blocks() {
        let [alice, _] = sender_keys();
        let mut p = signed_chain_node();
        p.submit_tx(signed_transfer(&alice, 0)).unwrap();
        let block = produce_as_leader(&mut p, 0);
        assert!(!block.receipts.is_empty() && block.proposer_sig.is_some());

        // Without the root: byte for byte the old format.
        let plain = serde_json::to_vec(&block).unwrap();
        let as_old: OldBlock = serde_json::from_slice(&plain).unwrap();
        assert_eq!(serde_json::to_vec(&as_old).unwrap(), plain);

        // old -> new
        let from_old: Block =
            serde_json::from_slice(&serde_json::to_vec(&as_old).unwrap()).unwrap();
        assert_eq!(from_old.producer_receipts_root, None);
        assert_eq!(from_old.hash, block.hash);
        assert!(p.header_commits_to_hash(&from_old));

        // new -> old, with the root: an older binary reads the block (it
        // checks `receipts`, as it does today for such a block).
        let mut kept = block.clone();
        kept.producer_receipts_root = Some(B256::repeat_byte(0x5a));
        let bytes = serde_json::to_vec(&kept).unwrap();
        let old: OldBlock = serde_json::from_slice(&bytes).expect("older binaries decode it");
        assert_eq!(old.hash, kept.hash);
        assert_eq!(old.receipts.len(), kept.receipts.len());
        assert_eq!(old.proposer_sig, kept.proposer_sig);

        // new -> new, through both storage backends.
        for backend in ["sled", "redb"] {
            let dir = tempdir().unwrap();
            let store: Box<dyn StateBackend> = match backend {
                "sled" => Box::new(PersistentState::open(dir.path()).unwrap()),
                _ => Box::new(RedbState::open(dir.path()).unwrap()),
            };
            store.store_block(&kept).unwrap();
            let loaded = store.load_block(kept.number).unwrap().unwrap();
            assert_eq!(
                loaded.producer_receipts_root, kept.producer_receipts_root,
                "{backend}"
            );
            assert_eq!(serde_json::to_vec(&loaded).unwrap(), bytes, "{backend}");
        }
    }

    /// Blocks 1-6 of a chain stored the way 131071 stores 2,670,941: block 2's
    /// receipts are not the ones its hash commits to, and nobody has those.
    fn history_with_an_unverifiable_block() -> Vec<Block> {
        let [alice, carol] = sender_keys();
        let mut p = signed_chain_node();
        let mut blocks = Vec::new();
        for (key, nonce) in [
            (Some(&alice), 0),
            (Some(&carol), 0),
            (Some(&alice), 1),
            (None, 0),
            (Some(&alice), 2),
            (None, 0),
        ] {
            if let Some(key) = key {
                p.submit_tx(signed_transfer(key, nonce)).unwrap();
            }
            blocks.push(produce_as_leader(&mut p, 0));
        }
        blocks[1].receipts[0].output = Bytes::from(vec![0xEE]);
        let checker = signed_chain_node();
        for b in &blocks {
            assert_eq!(checker.header_commits_to_hash(b), b.number != 2);
        }
        blocks
    }

    fn checkpoint(blocks: &[Block], height: u64) -> crate::config::HistoryCheckpoint {
        crate::config::HistoryCheckpoint {
            height,
            hash: blocks[height as usize - 1].hash,
        }
    }

    fn sync(e: &mut Engine, blocks: &[Block]) {
        for b in blocks {
            e.import_block(b.clone());
        }
    }

    #[test]
    fn below_the_checkpoint_a_block_that_cannot_re_derive_its_hash_is_accepted() {
        let blocks = history_with_an_unverifiable_block();
        let mut without = signed_chain_node();
        sync(&mut without, &blocks);
        assert_eq!(
            without.latest_height(),
            1,
            "no checkpoint: refused as before"
        );

        let mut s = signed_chain_node();
        s.set_history_checkpoint(Some(checkpoint(&blocks, 4)));
        sync(&mut s, &blocks);
        assert_eq!(s.latest_height(), 6);
        let p_root = {
            // The producer's state, reached by the syncing node through the
            // block it could not check.
            let mut reference = signed_chain_node();
            reference.set_history_checkpoint(Some(checkpoint(&blocks, 4)));
            sync(&mut reference, &blocks);
            reference.evm.state.compute_state_root()
        };
        assert_eq!(s.evm.state.compute_state_root(), p_root);
        assert_eq!(s.evm.state.compute_state_root(), blocks[5].state_root);
        assert_eq!(
            s.evm
                .state
                .load_block(2)
                .unwrap()
                .unwrap()
                .producer_receipts_root,
            None,
            "nothing to keep: the root its hash commits to is unknown"
        );
    }

    #[test]
    fn below_the_checkpoint_every_other_check_still_applies() {
        let blocks = history_with_an_unverifiable_block();
        let cp = checkpoint(&blocks, 4);
        // A broken parent link, on the block that cannot re-derive its hash
        // and on one whose hash no longer re-derives because of the edit.
        for height in [2usize, 3] {
            let mut broken = blocks.clone();
            broken[height - 1].parent_hash = B256::repeat_byte(0x99);
            let mut s = signed_chain_node();
            s.set_history_checkpoint(Some(cp));
            sync(&mut s, &broken);
            assert_eq!(
                s.latest_height(),
                height as u64 - 1,
                "parent link at {height}"
            );
        }
        // A sender the transaction's signature does not prove.
        let mut forged = blocks.clone();
        forged[1].transactions[0].from = Address::repeat_byte(0x66);
        let mut s = signed_chain_node();
        s.set_history_checkpoint(Some(cp));
        sync(&mut s, &forged);
        assert_eq!(s.latest_height(), 1, "forged sender below the checkpoint");
    }

    #[test]
    fn at_and_above_the_checkpoint_a_block_must_re_derive_its_hash() {
        let blocks = history_with_an_unverifiable_block();
        let mut above = blocks.clone();
        above[4].receipts[0].output = Bytes::from(vec![0xEE]);
        let mut s = signed_chain_node();
        s.set_history_checkpoint(Some(checkpoint(&blocks, 4)));
        sync(&mut s, &above);
        assert_eq!(s.latest_height(), 4, "block 5 is above the checkpoint");
        // At its head now: the next block arrives live and is held to the
        // full check too.
        s.import_block(above[4].clone());
        assert_eq!(s.latest_height(), 4);
        s.import_block(blocks[4].clone());
        assert_eq!(
            s.latest_height(),
            6,
            "the intact copy imports, then the block 6 buffered behind it"
        );

        let mut at = signed_chain_node();
        at.set_history_checkpoint(Some(checkpoint(&blocks, 2)));
        sync(&mut at, &blocks);
        assert_eq!(
            at.latest_height(),
            1,
            "the checkpoint block itself must commit"
        );
    }

    #[test]
    fn a_wrong_checkpoint_hash_stops_the_sync_at_its_height() {
        let blocks = history_with_an_unverifiable_block();
        let mut s = signed_chain_node();
        s.set_history_checkpoint(Some(crate::config::HistoryCheckpoint {
            height: 4,
            hash: B256::repeat_byte(0x42),
        }));
        sync(&mut s, &blocks);
        assert_eq!(s.latest_height(), 3);
    }

    /// The relaxed block carries nothing its hash binds, so a peer can edit
    /// it; the state at the checkpoint gives the edit away.
    #[test]
    fn history_that_does_not_reach_the_checkpoint_state_is_refused_there() {
        let blocks = history_with_an_unverifiable_block();
        let mut fake = blocks.clone();
        fake[1].transactions.clear();
        fake[1].receipts.clear();
        let cp = checkpoint(&blocks, 4);
        let mut s = signed_chain_node();
        s.set_history_checkpoint(Some(cp));
        sync(&mut s, &fake);
        assert_eq!(
            s.latest_height(),
            3,
            "accepted up to the checkpoint, not past it"
        );
        assert_eq!(s.block_number, 4);

        // The refused block was undone: the node holds the state of its
        // height 3, on disk too, and refuses the checkpoint again on retry.
        let mut reference = signed_chain_node();
        reference.set_history_checkpoint(Some(cp));
        sync(&mut reference, &fake[..3]);
        assert_eq!(
            s.evm.state.compute_state_root(),
            reference.evm.state.compute_state_root()
        );
        assert_eq!(s.evm.state.persisted_height().unwrap(), Some(3));
        s.import_block(fake[3].clone());
        assert_eq!(s.latest_height(), 3);
        assert_eq!(
            s.evm.state.compute_state_root(),
            reference.evm.state.compute_state_root()
        );
    }
}

/// Precompile calls run through a process-wide context that the engine
/// installs per block (one engine per process in production). Under `cargo
/// test` many engines run on parallel threads, so each block execution / call
/// holds this lock from installing the context until it is cleared. Never
/// taken by tests directly (a std mutex is not reentrant).
#[cfg(test)]
pub(crate) fn precompile_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod open_validator_set_tests {
    use super::*;
    use crate::staking::{ValidatorSetParams, ValidatorStatus};
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;

    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }

    fn params() -> ValidatorSetParams {
        ValidatorSetParams {
            activation_height: 1,
            epoch_blocks: 10,
            min_self_stake: U256::from(1_000u64) * U256::from(MRSN),
            max_validators: 12,
            unbonding_blocks: 50,
            jail_miss_bps: 2_000,
            jail_min_slots: 2,
            rewards_to_operator_height: 0,
            jail_escalation_height: 0,
            bench_height: 0,
            restart_grace_height: 0,
            delegator_share_height: 0,
            max_validators_height: 0,
            max_validators_after: 0,
        }
    }

    fn engine() -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let mut e = Engine::new_with_backend(131071, sub, "redb");
        std::mem::forget(dir);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        e.set_validator_set_params(params());
        e
    }

    /// Run `f` with this thread's block clock shifted by `secs` (tests only).
    fn skewed<T>(secs: u64, f: impl FnOnce() -> T) -> T {
        super::TEST_CLOCK_SKEW_SECS.with(|c| c.set(secs));
        let out = f();
        super::TEST_CLOCK_SKEW_SECS.with(|c| c.set(0));
        out
    }

    /// Produce the next block signed by the leader at `round` (the set for
    /// that height is fixed by the epoch transition first, as in production).
    fn produce(e: &mut Engine, round: u64, skip: &[Address]) -> Block {
        e.maybe_epoch_transition(e.block_number);
        let mut r = round;
        let leader = loop {
            let l = e.leader_for_height(e.block_number, r).expect("leader");
            if skip.contains(&l) {
                r += 1;
                continue;
            }
            break l;
        };
        let k = (1..=6u8)
            .map(key)
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .expect("leader key");
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        let (sr, ss, v) = crate::crypto::sign_block_proposal(b.number, b.hash, &k);
        b.proposer_sig = Some((sr, ss, v));
        if let Some(last) = e.chain.last_mut()
            && last.number == b.number
        {
            last.proposer = leader;
            last.proposer_sig = b.proposer_sig;
        }
        b
    }

    /// A network split benches each side's absent validators on the other
    /// side (three missed leader slots), so the two sides elect leaders from
    /// different rotations. Once the split heals, fork choice still weighs
    /// the other branch (signed by staked validators; the leader schedule it
    /// followed is its own history's) and the side on the losing branch
    /// switches, ending on the other side's head, state and rotation.
    #[test]
    fn a_split_with_benched_leaders_on_each_side_still_heals() {
        let mut prm = params();
        prm.bench_height = 1;
        prm.epoch_blocks = 1_800; // no epoch boundary (jail) inside the split
        let (mut a, mut b) = (engine(), engine());
        for e in [&mut a, &mut b] {
            e.set_validator_set_params(prm.clone());
        }
        let (side_a, side_b) = ([addr(1), addr(2)], [addr(3), addr(4)]);
        for _ in 0..12 {
            let blk = produce(&mut a, 0, &[]);
            b.maybe_epoch_transition(b.block_number);
            b.import_block(blk);
        }
        assert_eq!(a.latest_height(), b.latest_height());
        let fork_height = a.block_number;
        let mut a_branch: Vec<Block> = (0..30).map(|_| produce(&mut a, 0, &side_b)).collect();
        // The other side stamps its blocks 100 s apart (TEST_CLOCK_SKEW_SECS):
        // two branches built within one second could otherwise be identical
        // at first and part later than `fork_height`.
        let mut b_branch: Vec<Block> = skewed(100, || {
            (0..30).map(|_| produce(&mut b, 0, &side_a)).collect()
        });
        let benched_a = a.benched_validators(a.block_number);
        let benched_b = b.benched_validators(b.block_number);
        assert!(
            side_b.iter().all(|v| benched_a.contains(v)),
            "{benched_a:?}"
        );
        assert!(
            side_a.iter().all(|v| benched_b.contains(v)),
            "{benched_b:?}"
        );
        // The longer branch has the higher hash where they part.
        let a_longer = a_branch[0].hash > b_branch[0].hash;
        if a_longer {
            a_branch.extend((0..30).map(|_| produce(&mut a, 0, &side_b)));
        } else {
            b_branch.extend(skewed(100, || {
                (0..30)
                    .map(|_| produce(&mut b, 0, &side_a))
                    .collect::<Vec<_>>()
            }));
        }
        let (long, short, long_branch, short_branch) = if a_longer {
            (&mut a, &mut b, &a_branch, &b_branch)
        } else {
            (&mut b, &mut a, &b_branch, &a_branch)
        };
        for blk in long_branch {
            short.import_block(blk.clone());
        }
        for blk in short_branch {
            long.import_block(blk.clone());
        }
        let grace = std::time::Duration::ZERO;
        assert_eq!(
            long.resolve_unfinalized_split(grace),
            None,
            "the longer side keeps its branch"
        );
        let switched = short
            .resolve_unfinalized_split(grace)
            .expect("the shorter side switches");
        assert_eq!(
            switched,
            (fork_height, short_branch[0].hash, long_branch[0].hash)
        );
        assert_eq!(
            short.block_by_number(short.latest_height()).map(|x| x.hash),
            Some(long_branch[59].hash)
        );
        assert_eq!(
            short.evm.state.compute_state_root(),
            long.evm.state.compute_state_root()
        );
        assert_eq!(
            short.leader_rotation(short.block_number),
            long.leader_rotation(long.block_number)
        );
    }

    /// Produce the next block the way the node does: it decides it leads the
    /// height before the block (and so the epoch transition) runs.
    fn produce_as_the_node_does(e: &mut Engine, skip: &[Address]) -> Block {
        let mut r = 0;
        while skip.contains(&e.leader_for_height(e.block_number, r).expect("leader")) {
            r += 1;
        }
        let leader = e.leader_for_height(e.block_number, r).expect("leader");
        let k = (1..=6u8)
            .map(key)
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .expect("leader key");
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        b.proposer_sig = Some(crate::crypto::sign_block_proposal(b.number, b.hash, &k));
        if let Some(last) = e.chain.last_mut()
            && last.number == b.number
        {
            last.proposer = leader;
            last.proposer_sig = b.proposer_sig;
        }
        b
    }

    #[test]
    fn live_validators_are_never_charged_a_miss_when_the_set_changes_at_a_boundary() {
        let (mut p, mut c) = (engine(), engine());
        let v5 = addr(5);
        let operator = Address::from_slice(&[0x55; 20]);
        let stake = U256::from(5_000u64) * U256::from(MRSN);
        let live: Vec<Address> = (1..=4u8).map(addr).collect();
        let (mut charged, mut sizes) = (Vec::new(), Vec::new());
        // v5 joins at 10 and never shows up: jailed at 20, back at 30,
        // jailed again at 40. The set changes at every boundary.
        for h in 1..=40u64 {
            if h == 2 {
                for e in [&mut p, &mut c] {
                    e.orders
                        .state
                        .staking
                        .register_validator(operator, v5, stake, 500, h)
                        .unwrap();
                }
            }
            let b = produce_as_the_node_does(&mut p, &[v5]);
            c.import_block(b.clone());
            assert_eq!(c.latest_height(), h, "the follower accepts block {h}");
            for v in &live {
                let missed = p.orders.state.staking.registry[v].missed_slots;
                if missed > 0 {
                    charged.push((h, *v, missed));
                }
            }
            if h % 10 == 0 {
                sizes.push(p.consensus.validators().len());
            }
        }
        assert_eq!(sizes, [5, 4, 5, 4]);
        assert!(
            charged.is_empty(),
            "live validators charged misses: {charged:?}"
        );
    }

    /// A fresh process starts from the genesis validators in its config; the
    /// active set installed at the last boundary (with its stakes) must be
    /// restored, or the restarted node runs a different schedule than the
    /// network until the next boundary.
    #[test]
    fn restart_restores_the_active_set_and_its_stakes_sled() {
        restart_restores_the_active_set_and_its_stakes("sled");
    }

    #[test]
    fn restart_restores_the_active_set_and_its_stakes_redb() {
        restart_restores_the_active_set_and_its_stakes("redb");
    }

    fn restart_restores_the_active_set_and_its_stakes(backend: &str) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("engine");
        std::fs::create_dir_all(&path).unwrap();
        // Both backends persist the registry and the installed set.
        let build = |path: &std::path::Path| {
            let mut e = Engine::new_with_backend(131071, path, backend);
            for i in 1..=4u8 {
                e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                    .unwrap();
            }
            e.set_validator_set_params(params());
            e
        };
        let mut p = build(&path);
        let v5 = addr(5);
        let operator = Address::from_slice(&[0x55; 20]);
        while p.block_number < 13 {
            if p.block_number == 2 {
                // After activation seeded the genesis validators, as in production.
                p.orders
                    .state
                    .staking
                    .register_validator(operator, v5, U256::from(5_000u64) * U256::from(MRSN), 0, 2)
                    .unwrap();
            }
            produce(&mut p, 0, &[]);
        }
        assert!(
            p.validator_addresses().contains(&v5),
            "v5 active after the boundary at 10"
        );
        assert_eq!(p.validator_addresses().len(), 5, "genesis four plus v5");
        p.evm.state.flush().unwrap();
        let mut expected: Vec<(Address, U256)> = p
            .consensus
            .validators()
            .iter()
            .map(|v| (v.address, v.stake))
            .collect();
        expected.sort();
        drop(p);

        let mut r = build(&path);
        assert_eq!(
            r.validator_addresses().len(),
            4,
            "a fresh process knows only the genesis set"
        );
        r.restore_consensus_set();
        let mut got: Vec<(Address, U256)> = r
            .consensus
            .validators()
            .iter()
            .map(|v| (v.address, v.stake))
            .collect();
        got.sort();
        assert_eq!(
            got, expected,
            "restored set and stakes match what was installed"
        );
    }

    /// The consensus set follows the cap switch on a produced chain: five
    /// slots until the first boundary at or after `max_validators_height`,
    /// six from there, so the newcomer with the smaller stake waits until then.
    #[test]
    fn consensus_set_grows_at_the_cap_switch() {
        let mut p = engine();
        p.set_validator_set_params(ValidatorSetParams {
            max_validators: 5,
            max_validators_height: 25,
            max_validators_after: 6,
            ..params()
        });
        let operator = Address::from_slice(&[0x55; 20]);
        while p.block_number < 23 {
            if p.block_number == 2 {
                for i in 5..=6u8 {
                    let stake = U256::from(5_000u64 + u64::from(i)) * U256::from(MRSN);
                    p.orders
                        .state
                        .staking
                        .register_validator(operator, addr(i), stake, 0, 2)
                        .unwrap();
                }
            }
            produce(&mut p, 0, &[]);
        }
        let set = p.validator_addresses();
        assert_eq!(set.len(), 5, "boundaries 10 and 20 are before the switch");
        assert!(set.contains(&addr(6)) && !set.contains(&addr(5)));
        while p.block_number < 33 {
            produce(&mut p, 0, &[]);
        }
        let set = p.validator_addresses();
        assert_eq!(set.len(), 6, "boundary 30 is the first at or after 25");
        assert!(set.contains(&addr(5)));
    }

    /// A validator that misses three leader slots is dropped from the rotation
    /// for the rest of the epoch: from then on the chain does not spend a
    /// failover round on it, the producer and an importer compute the same
    /// rotation, and the epoch boundary jails it. It comes back when the jail
    /// ends and is benched again after three misses, not one round earlier.
    #[test]
    fn dead_leader_is_benched_after_three_misses() {
        let mut p = engine();
        let mut c = engine();
        let mut prm = params();
        prm.bench_height = 1;
        prm.epoch_blocks = 40; // five validators → eight leader slots each per epoch
        prm.jail_min_slots = 5; // more than the bench threshold: the bench must make the jail happen
        for e in [&mut p, &mut c] {
            e.set_validator_set_params(prm.clone());
        }
        let v5 = addr(5);
        let operator = Address::from_slice(&[0x55; 20]);
        // Bring both to the boundary at 40 where v5 is active. Registration
        // happens after activation seeded the genesis validators, as in
        // production (registering before it would leave the registry without
        // them and the set with v5 alone).
        while p.block_number < 40 {
            if p.block_number == 2 {
                for e in [&mut p, &mut c] {
                    e.orders
                        .state
                        .staking
                        .register_validator(
                            operator,
                            v5,
                            U256::from(5_000u64) * U256::from(MRSN),
                            0,
                            2,
                        )
                        .unwrap();
                }
            }
            let b = produce(&mut p, 0, &[]);
            c.maybe_epoch_transition(c.block_number);
            c.import_block(b);
        }
        p.maybe_epoch_transition(p.block_number);
        assert!(p.validator_addresses().contains(&v5), "v5 active from 40");
        assert_eq!(p.validator_addresses().len(), 5, "genesis four plus v5");
        assert!(p.benched_validators(p.block_number).is_empty());

        // v5 is dead. Count the failover rounds the network spends on it.
        let mut rounds_on_v5 = 0u64;
        let mut benched_at = None;
        while p.block_number < 80 {
            let h = p.block_number;
            let was_leader = p.leader_for_height(h, 0) == Some(v5);
            let b = produce(&mut p, 0, &[v5]);
            if was_leader {
                rounds_on_v5 += 1;
            }
            c.maybe_epoch_transition(c.block_number);
            c.import_block(b.clone());
            assert_eq!(
                c.latest_height(),
                p.latest_height(),
                "follower imported #{h}"
            );
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "state roots agree at #{}",
                b.number
            );
            if benched_at.is_none() && p.benched_validators(p.block_number).contains(&v5) {
                benched_at = Some(p.block_number);
            }
        }
        let benched_at = benched_at.expect("v5 benched within the epoch");
        assert_eq!(
            p.orders.state.staking.registry[&v5].missed_slots, 3,
            "exactly three misses, then out of the rotation"
        );
        assert_eq!(
            rounds_on_v5, 3,
            "the network spent three failover rounds on v5, not more"
        );
        // With five validators, three misses take at most 15 blocks; the bench
        // happened well before the boundary at 80.
        assert!(benched_at <= 55, "benched mid-epoch at #{benched_at}");
        for h in benched_at..80 {
            for r in 0..MAX_LEADER_ROUND_WINDOW {
                assert_ne!(
                    p.leader_for_height(h, r),
                    Some(v5),
                    "benched: never leader at {h}/{r}"
                );
                assert_eq!(
                    p.leader_for_height(h, r),
                    c.leader_for_height(h, r),
                    "same rotation"
                );
            }
        }
        assert!(
            p.validator_addresses().contains(&v5),
            "benched, not removed: still votes"
        );

        // Boundary at 80: jailed although it saw fewer than jail_min_slots slots.
        p.maybe_epoch_transition(p.block_number);
        assert_eq!(
            p.orders.state.staking.status_of(v5),
            Some(ValidatorStatus::Jailed),
            "boundary jails the benched validator"
        );
        assert!(!p.validator_addresses().contains(&v5));
    }

    /// From `rewards_to_operator_height`, a registered validator's block
    /// reward lands on its operator wallet; before that on the node identity.
    /// Producer and importer agree on the state root either way.
    #[test]
    fn block_reward_moves_to_the_operator_wallet_at_the_configured_height() {
        let mut p = engine();
        let mut c = engine();
        let mut prm = params();
        prm.rewards_to_operator_height = 25;
        for e in [&mut p, &mut c] {
            e.set_validator_set_params(prm.clone());
            // Test engines have no token economics: switch on the testnet
            // schedule so blocks actually pay rewards.
            e.set_token_economics(
                U256::from(2u64).pow(U256::from(89u64)) - U256::from(1u64),
                U256::from(2u64).pow(U256::from(61u64)) - U256::from(1u64),
                33_550_336,
            );
        }
        let v5 = addr(5);
        let operator = Address::from_slice(&[0x55; 20]);
        let stake = U256::from(5_000u64) * U256::from(MRSN);
        for e in [&mut p, &mut c] {
            e.fund_account(v5, U256::ZERO, 0);
            e.fund_account(operator, U256::ZERO, 0);
        }
        // Register after activation (block 1) seeded the genesis validators,
        // so the set is the genesis four plus v5 rather than v5 alone.
        for e in [&mut p, &mut c] {
            if e.block_number == 0 {
                let b = produce(e, 0, &[]);
                drop(b);
            }
        }
        for e in [&mut p, &mut c] {
            e.orders
                .state
                .staking
                .register_validator(operator, v5, stake, 0, 1)
                .unwrap();
        }
        let mut identity_gain_before = U256::ZERO;
        let mut identity_gain_after = U256::ZERO;
        let mut operator_gain_before = U256::ZERO;
        let mut operator_gain_after = U256::ZERO;
        // v5 is eligible from epoch 2 (registered in epoch 0, active from 10).
        while p.block_number < 45 {
            let h = p.block_number;
            let id0 = p.get_balance(v5).unwrap();
            let op0 = p.get_balance(operator).unwrap();
            let b = produce(&mut p, 0, &[]);
            c.maybe_epoch_transition(c.block_number);
            c.import_block(b.clone());
            assert_eq!(
                c.latest_height(),
                p.latest_height(),
                "follower imported #{h}"
            );
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "state roots agree at #{}",
                b.number
            );
            let id_gain = p.get_balance(v5).unwrap().saturating_sub(id0);
            let op_gain = p.get_balance(operator).unwrap().saturating_sub(op0);
            if b.number < 25 {
                identity_gain_before += id_gain;
                operator_gain_before += op_gain;
            } else {
                identity_gain_after += id_gain;
                operator_gain_after += op_gain;
            }
        }
        assert!(
            p.validator_addresses().contains(&v5),
            "v5 is in the active set"
        );
        assert!(
            !identity_gain_before.is_zero(),
            "identity earned before the switch"
        );
        assert!(
            operator_gain_before.is_zero(),
            "operator earned nothing before the switch"
        );
        assert!(
            identity_gain_after.is_zero(),
            "identity earns nothing after the switch"
        );
        assert!(
            !operator_gain_after.is_zero(),
            "operator earns after the switch"
        );
    }

    #[test]
    fn the_failover_clock_ignores_a_head_stamped_before_its_parent() {
        // 1 Nov: 3,330,197 was stamped 4,429 s before 3,330,196.
        assert_eq!(round_anchor(1_000, Some(5_429)), 5_429);
        assert_eq!(round_anchor(5_431, Some(5_429)), 5_431);
        assert_eq!(round_anchor(7, None), 7);
    }

    #[test]
    fn a_block_stamped_before_its_parent_is_out_of_order_from_the_switch() {
        assert!(timestamp_in_order(None, 50, 10, Some(20)), "rule off");
        assert!(
            timestamp_in_order(Some(60), 50, 10, Some(20)),
            "before the switch"
        );
        assert!(
            !timestamp_in_order(Some(50), 50, 10, Some(20)),
            "at the switch"
        );
        assert!(
            timestamp_in_order(Some(50), 51, 20, Some(20)),
            "same second is fine"
        );
        assert!(
            timestamp_in_order(Some(0), 1, 10, None),
            "no parent to compare with"
        );
    }

    /// From `timestamp_order_height` an importer refuses a block stamped
    /// before its parent; before it, the same block imports.
    #[test]
    fn an_importer_refuses_a_block_stamped_before_its_parent_from_the_switch() {
        for rule in [None, Some(1)] {
            let mut p = engine();
            let mut c = engine();
            c.set_timestamp_order_height(rule);
            let b1 = produce(&mut p, 0, &[]);
            c.maybe_epoch_transition(c.block_number);
            c.import_block(b1.clone());
            assert_eq!(c.latest_height(), b1.number);
            let b2 = produce(&mut p, 0, &[]);
            // The importer's parent says it was stamped an hour after b2.
            c.chain.last_mut().unwrap().timestamp = b2.timestamp + 3_600;
            c.maybe_epoch_transition(c.block_number);
            c.import_block(b2.clone());
            match rule {
                None => assert_eq!(c.latest_height(), b2.number, "imports before the switch"),
                Some(_) => assert_eq!(c.latest_height(), b1.number, "refused from the switch"),
            }
        }
    }

    /// A producer whose clock is behind the chain stamps the parent's time.
    #[test]
    fn a_producer_never_stamps_a_block_before_its_parent() {
        let mut p = engine();
        produce(&mut p, 0, &[]);
        let ahead = p.chain.last().unwrap().timestamp + 3_600;
        p.chain.last_mut().unwrap().timestamp = ahead;
        let b = produce(&mut p, 0, &[]);
        assert_eq!(b.timestamp, ahead);
    }

    /// Delegators of a validator with self-stake S and delegations D earn
    /// D / (S + 2D) of its block reward before `delegator_share_height` and
    /// D / (S + D) from it. Producer and importer agree on the root throughout.
    #[test]
    fn delegators_earn_their_share_of_the_stake_from_the_configured_height() {
        let mut p = engine();
        let mut c = engine();
        let mut prm = params();
        prm.rewards_to_operator_height = 1;
        prm.delegator_share_height = 35;
        for e in [&mut p, &mut c] {
            e.set_validator_set_params(prm.clone());
            e.set_token_economics(
                U256::from(2u64).pow(U256::from(89u64)) - U256::from(1u64),
                U256::from(2u64).pow(U256::from(61u64)) - U256::from(1u64),
                33_550_336,
            );
        }
        let v5 = addr(5);
        let operator = Address::from_slice(&[0x55; 20]);
        let delegator = Address::from_slice(&[0x66; 20]);
        let self_stake = U256::from(1_000u64) * U256::from(MRSN);
        let delegated = U256::from(3_000u64) * U256::from(MRSN);
        for e in [&mut p, &mut c] {
            e.fund_account(v5, U256::ZERO, 0);
            e.fund_account(operator, U256::ZERO, 0);
            if e.block_number == 0 {
                drop(produce(e, 0, &[]));
            }
            e.orders
                .state
                .staking
                .register_validator(operator, v5, self_stake, 0, 1)
                .unwrap();
            e.orders
                .state
                .staking
                .delegate(delegator, v5, delegated)
                .unwrap();
        }
        let escrow = crate::precompile_abi::STAKING_PRECOMPILE;
        let mut before = Vec::new();
        let mut after = Vec::new();
        while p.block_number < 50 {
            let escrow0 = p.get_balance(escrow).unwrap();
            let b = produce(&mut p, 0, &[]);
            c.maybe_epoch_transition(c.block_number);
            c.import_block(b.clone());
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "state roots agree at #{}",
                b.number
            );
            let Some(r) = b.rewards.iter().find(|r| r.address == v5) else {
                continue;
            };
            let cut = p.get_balance(escrow).unwrap().saturating_sub(escrow0);
            if b.number < 35 {
                before.push((r.amount, cut));
            } else {
                after.push((r.amount, cut));
            }
        }
        assert!(!before.is_empty(), "v5 earned before the switch");
        assert!(!after.is_empty(), "v5 earned after the switch");
        for (reward, cut) in before {
            assert_eq!(
                cut,
                reward * delegated / (self_stake + delegated + delegated)
            );
        }
        for (reward, cut) in after {
            assert_eq!(cut, reward * delegated / (self_stake + delegated));
        }
    }

    #[test]
    fn register_activate_jail_rehabilitate_exit_and_importer_agrees() {
        let mut p = engine(); // producer
        let mut c = engine(); // clean follower, imports each block as it is produced
        let v5 = addr(5);
        let operator = Address::from_slice(&[0x55; 20]);
        let stake = U256::from(5_000u64) * U256::from(MRSN);

        // Drives one height on both nodes: state mutations first (same height
        // on both, like a tx in that block would), then produce and import.
        let step = |p: &mut Engine, c: &mut Engine, skip: &[Address]| {
            let h = p.block_number;
            if h == 2 {
                for e in [&mut *p, &mut *c] {
                    e.orders
                        .state
                        .staking
                        .register_validator(operator, v5, stake, 500, h)
                        .unwrap();
                }
            }
            if h == 31 {
                for e in [&mut *p, &mut *c] {
                    e.orders
                        .state
                        .staking
                        .unregister_validator(operator, v5)
                        .unwrap();
                }
            }
            let b = produce(p, 0, skip);
            c.import_block(b.clone());
            assert_eq!(
                c.latest_height(),
                b.number,
                "follower applied block {}",
                b.number
            );
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "roots agree at height {}",
                b.number
            );
        };

        for _ in 1..=3u64 {
            step(&mut p, &mut c, &[]);
        }
        assert_eq!(
            p.consensus.validators().len(),
            4,
            "not yet an epoch boundary"
        );
        assert_eq!(
            p.orders.state.staking.status_of(v5),
            Some(ValidatorStatus::Pending)
        );

        for _ in 4..=9u64 {
            step(&mut p, &mut c, &[]);
        }
        // Epoch 1 (10..19): v5 is admitted at 10 but never shows up.
        for _ in 10..=19u64 {
            step(&mut p, &mut c, &[v5]);
        }
        assert_eq!(
            p.consensus.validators().len(),
            5,
            "epoch 1 active set includes the newcomer"
        );
        assert!(p.validator_addresses().contains(&v5));
        assert_eq!(
            p.orders.state.staking.status_of(v5),
            Some(ValidatorStatus::Active)
        );
        let missed = p.orders.state.staking.registry[&v5].missed_slots;
        assert!(
            missed >= 2,
            "v5 had leader slots in epoch 1 and missed them all (missed={missed})"
        );

        // Height 20 judges epoch 1: jailed for epoch 2.
        step(&mut p, &mut c, &[]);
        assert_eq!(
            p.orders.state.staking.status_of(v5),
            Some(ValidatorStatus::Jailed)
        );
        assert_eq!(p.consensus.validators().len(), 4);
        assert!(!p.validator_addresses().contains(&v5));

        // Epoch 2 passes; at 30 it is eligible again and returns.
        for _ in 21..=30u64 {
            step(&mut p, &mut c, &[]);
        }
        assert_eq!(
            p.orders.state.staking.status_of(v5),
            Some(ValidatorStatus::Active),
            "rehabilitated after one epoch"
        );
        assert_eq!(p.consensus.validators().len(), 5);

        // Operator leaves at 31; removed at 40, self-stake unbonding.
        for _ in 31..=40u64 {
            step(&mut p, &mut c, &[]);
        }
        assert!(
            !p.orders.state.staking.registry.contains_key(&v5),
            "removed at the epoch boundary"
        );
        assert_eq!(p.consensus.validators().len(), 4);
        let unb = p
            .orders
            .state
            .staking
            .unbondings
            .get(&operator)
            .expect("unbonding entry for the operator");
        assert_eq!(unb[0].amount, stake);
        assert_eq!(unb[0].unlock_at, 40 + 50);

        // Follower ends identical.
        assert_eq!(c.validator_addresses(), p.validator_addresses());
        assert_eq!(
            c.orders.state.staking.current_epoch,
            p.orders.state.staking.current_epoch
        );
        assert_eq!(
            c.evm.state.compute_state_root(),
            p.evm.state.compute_state_root()
        );
    }

    /// ABI-encode registerValidator(address,uint256,uint256,bytes).
    fn register_calldata(identity: Address, stake: U256, commission: u64, proof: &[u8]) -> Vec<u8> {
        let mut d = crate::precompile_abi::register_validator_selector().to_vec();
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(identity.as_slice());
        d.extend_from_slice(&w);
        d.extend_from_slice(&stake.to_be_bytes::<32>());
        d.extend_from_slice(&U256::from(commission).to_be_bytes::<32>());
        d.extend_from_slice(&U256::from(128u64).to_be_bytes::<32>()); // offset of bytes
        d.extend_from_slice(&U256::from(proof.len() as u64).to_be_bytes::<32>());
        d.extend_from_slice(proof);
        d.resize(d.len() + (32 - proof.len() % 32) % 32, 0);
        d
    }

    #[test]
    fn register_through_the_precompile_with_the_node_key_proof() {
        let mut e = engine();
        let operator = Address::from_slice(&[0x77; 20]);
        let node_key = key(9);
        let identity = crate::crypto::address_from_signing_key(&node_key);
        e.fund_account(operator, U256::from(20_000u64) * U256::from(MRSN), 0);
        let stake = U256::from(1_000u64) * U256::from(MRSN);
        let proof = crate::crypto::sign_validator_registration(operator, identity, &node_key);

        // Wrong proof (signed for a different operator) is rejected: nothing registered, nothing escrowed.
        let bad = crate::crypto::sign_validator_registration(Address::ZERO, identity, &node_key);
        for (nonce, pr, expect_ok) in [(0u64, bad.clone(), false), (1u64, proof.clone(), true)] {
            let before = e.get_balance(operator).unwrap();
            e.submit_tx_unsigned(Transaction {
                from: operator,
                to: Some(crate::precompile_abi::STAKING_PRECOMPILE),
                value: U256::ZERO,
                data: Bytes::from(register_calldata(identity, stake, 500, &pr)),
                gas_limit: 300_000,
                gas_price: U256::from(1u64),
                nonce,
                chain_id: Some(e.chain_id),
                signature: None,
                tx_type: 0,
                shielded_payload: None,
                hash: None,
                raw: None,
            })
            .expect("tx accepted into mempool");
            produce(&mut e, 0, &[]);
            let registered = e.orders.state.staking.registry.contains_key(&identity);
            let after = e.get_balance(operator).unwrap();
            assert_eq!(
                registered, expect_ok,
                "registration outcome for proof #{nonce}"
            );
            if expect_ok {
                assert!(before - after >= stake, "self-stake escrowed");
                assert_eq!(
                    e.get_balance(crate::precompile_abi::STAKING_PRECOMPILE)
                        .unwrap(),
                    stake
                );
            } else {
                assert!(
                    before - after < U256::from(MRSN),
                    "only gas spent, stake refunded"
                );
            }
        }
        let reg = &e.orders.state.staking.registry[&identity];
        assert_eq!(reg.operator, operator);
        assert_eq!(reg.commission_bps, 500);
        assert_eq!(
            e.orders.state.staking.status_of(identity),
            Some(ValidatorStatus::Pending)
        );
    }

    #[test]
    fn registration_rules() {
        let mut e = engine();
        let op = Address::from_slice(&[0x66; 20]);
        let st = &mut e.orders.state.staking;
        assert_eq!(
            st.register_validator(op, addr(5), U256::from(999u64) * U256::from(MRSN), 0, 5),
            Err(crate::staking::StakingError::StakeTooLow)
        );
        assert!(
            st.register_validator(op, addr(5), U256::from(1_000u64) * U256::from(MRSN), 0, 5)
                .is_ok()
        );
        assert_eq!(
            st.register_validator(op, addr(5), U256::from(1_000u64) * U256::from(MRSN), 0, 5),
            Err(crate::staking::StakingError::AlreadyRegistered)
        );
        assert_eq!(
            st.unregister_validator(Address::ZERO, addr(5)),
            Err(crate::staking::StakingError::NotOperator)
        );
        assert!(st.rotate_identity(op, addr(5), addr(6)).is_ok());
        // Before activation nothing can register.
        let off = ValidatorSetParams {
            activation_height: 0,
            ..ValidatorSetParams::default()
        };
        st.set_params(off);
        assert_eq!(
            st.register_validator(
                op,
                Address::from_slice(&[0x77; 20]),
                U256::from(1_000u64) * U256::from(MRSN),
                0,
                5
            ),
            Err(crate::staking::StakingError::NotActive)
        );
    }
}

#[cfg(test)]
mod history_index_tests {
    use super::*;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine(backend: &str) -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let mut e = Engine::new_with_backend(131071, sub, backend);
        std::mem::forget(dir);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        e.fund_account(addr(9), U256::from(1_000u64) * U256::from(MRSN), 0);
        e
    }
    fn produce(e: &mut Engine) {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        e.set_local_validator(leader);
        e.execute_block().expect("produce");
    }
    /// A plain transfer from addr(9) so the block carries a transaction.
    fn transfer(e: &mut Engine, nonce: u64) {
        e.submit_tx_unsigned(Transaction {
            from: addr(9),
            to: Some(addr(7)),
            value: U256::from(MRSN),
            data: Bytes::new(),
            gas_limit: 50_000,
            gas_price: U256::from(1u64),
            nonce,
            chain_id: Some(e.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
    }

    #[test]
    fn hash_lookups_survive_the_in_memory_window() {
        for backend in ["sled", "redb"] {
            let mut e = engine(backend);
            // Six blocks, a transfer in every other one.
            for n in 0..6u64 {
                if n % 2 == 0 {
                    transfer(&mut e, n / 2);
                }
                produce(&mut e);
            }
            let old = e.chain[1].clone();
            let tx = old.transactions.first().cloned().unwrap_or_else(|| {
                e.chain[2]
                    .transactions
                    .first()
                    .cloned()
                    .expect("a block with a tx")
            });
            let tx_block = e
                .chain
                .iter()
                .find(|b| {
                    b.transactions
                        .iter()
                        .any(|t| t.canonical_hash() == tx.canonical_hash())
                })
                .cloned()
                .unwrap();

            // Everything is in memory: lookups work and agree with the window.
            assert_eq!(
                e.get_block_by_hash(old.hash).map(|b| b.number),
                Some(old.number),
                "{backend}"
            );
            let (b, idx) = e
                .find_transaction_located(tx.canonical_hash())
                .expect("tx in memory");
            assert_eq!((b.number, idx), (tx_block.number, 0));

            // Drop everything but the last block from the window; the
            // history index + block store must still answer.
            let keep = e.chain.len() - 1;
            e.chain.drain(0..keep);
            assert!(e.block_by_hash(old.hash).is_none(), "window really trimmed");
            assert_eq!(
                e.get_block_by_hash(old.hash).map(|b| b.hash),
                Some(old.hash),
                "{backend}: block by hash from disk"
            );
            let (b, idx) = e
                .find_transaction_located(tx.canonical_hash())
                .expect("tx via history index");
            assert_eq!(
                (b.number, idx),
                (tx_block.number, 0),
                "{backend}: tx location from disk"
            );
            assert_eq!(
                b.receipts.len(),
                b.transactions.len(),
                "{backend}: receipts travel with the block"
            );
            assert!(e.get_block_by_hash(B256::repeat_byte(0xAB)).is_none());
            assert!(
                e.find_transaction_located(B256::repeat_byte(0xCD))
                    .is_none()
            );

            // Ranges mix the on-disk store and the window.
            let range = e.blocks_in_range(1, e.latest_height());
            let numbers: Vec<u64> = range.iter().map(|b| b.number).collect();
            assert_eq!(
                numbers,
                (1..=e.latest_height()).collect::<Vec<_>>(),
                "{backend}: full range"
            );
            assert!(e.blocks_in_range(5, 2).is_empty());
        }
    }

    #[test]
    fn backfill_walks_from_the_tip_to_genesis_and_is_idempotent() {
        for backend in ["sled", "redb"] {
            let mut e = engine(backend);
            for n in 0..10u64 {
                if n % 3 == 0 {
                    transfer(&mut e, n / 3);
                }
                produce(&mut e);
            }
            let tip = e.latest_height();
            assert!(
                e.history_index_floor().is_none(),
                "{backend}: no floor before the first step"
            );
            // First step records the floor at tip+1 and indexes one batch below it.
            let after_first = e.backfill_history_index_step(4).unwrap();
            assert_eq!(after_first, Some(tip + 1 - 4), "{backend}");
            assert_eq!(e.history_index_floor(), Some(tip + 1 - 4));
            // Keep stepping until genesis is indexed.
            let mut steps = 0;
            while e.backfill_history_index_step(4).unwrap().is_some() {
                steps += 1;
                assert!(steps < 100, "{backend}: backfill must terminate");
            }
            assert_eq!(
                e.history_index_floor(),
                Some(0),
                "{backend}: floor reaches genesis"
            );
            // Done: further steps are no-ops that report completion.
            assert_eq!(e.backfill_history_index_step(4).unwrap(), None);
            // And every block is addressable by hash after trimming the window.
            let hashes: Vec<(u64, B256)> = e.chain.iter().map(|b| (b.number, b.hash)).collect();
            let keep = e.chain.len() - 1;
            e.chain.drain(0..keep);
            for (n, h) in hashes {
                assert_eq!(
                    e.get_block_by_hash(h).map(|b| b.number),
                    Some(n),
                    "{backend}: block {n}"
                );
            }
        }
    }

    /// Every block with its hash and the hashes of its transactions.
    fn history(e: &Engine) -> Vec<(u64, B256, Vec<B256>)> {
        (0..=e.latest_height())
            .filter_map(|n| e.get_block(n))
            .map(|b| {
                let txs = b.transactions.iter().map(|t| t.canonical_hash()).collect();
                (b.number, b.hash, txs)
            })
            .collect()
    }

    #[test]
    fn pruning_deletes_old_blocks_and_their_index_entries_and_keeps_the_rest() {
        for backend in ["sled", "redb"] {
            let mut e = engine(backend);
            for n in 0..12u64 {
                if n % 2 == 0 {
                    transfer(&mut e, n / 2);
                }
                produce(&mut e);
            }
            let tip = e.latest_height();
            let all = history(&e);
            assert!(
                all.iter().filter(|(_, _, txs)| !txs.is_empty()).count() >= 4,
                "{backend}: blocks with txs"
            );
            let root = e.evm.state.compute_state_root();
            // Reads must come from the store, not the in-memory window.
            let keep_in_memory = e.chain.len() - 1;
            e.chain.drain(0..keep_in_memory);

            assert_eq!(
                e.block_floor(),
                0,
                "{backend}: an archive node has no floor"
            );
            let keep = 4;
            let mut steps = 0;
            while let Some(floor) = e.prune_history_step(keep, 3).unwrap() {
                steps += 1;
                assert!(
                    floor <= tip + 1 - keep,
                    "{backend}: never past head + 1 - keep"
                );
                assert!(steps < 100, "{backend}: pruning must terminate");
            }
            assert!(steps >= 2, "{backend}: batches of 3 take several steps");
            let floor = tip + 1 - keep;
            assert_eq!(e.block_floor(), floor, "{backend}");
            assert_eq!(
                e.prune_history_step(keep, 3).unwrap(),
                None,
                "{backend}: nothing more is due"
            );

            for (n, hash, txs) in &all {
                if *n < floor {
                    assert!(e.get_block(*n).is_none(), "{backend}: block {n} is pruned");
                    assert!(
                        e.get_block_by_hash(*hash).is_none(),
                        "{backend}: hash of {n}"
                    );
                    assert_eq!(
                        e.evm.state.block_number_by_hash(*hash).unwrap(),
                        None,
                        "{backend}: index entry of {n} deleted"
                    );
                    for t in txs {
                        assert!(
                            e.find_transaction_located(*t).is_none(),
                            "{backend}: tx in {n}"
                        );
                        assert_eq!(
                            e.evm.state.tx_location(*t).unwrap(),
                            None,
                            "{backend}: tx index entry in {n} deleted"
                        );
                    }
                } else {
                    assert_eq!(
                        e.get_block(*n).map(|b| b.hash),
                        Some(*hash),
                        "{backend}: block {n} kept"
                    );
                    assert_eq!(
                        e.get_block_by_hash(*hash).map(|b| b.number),
                        Some(*n),
                        "{backend}: hash of {n}"
                    );
                    for t in txs {
                        assert_eq!(
                            e.find_transaction_located(*t).map(|(b, _)| b.number),
                            Some(*n),
                            "{backend}: tx in {n}"
                        );
                    }
                }
            }
            let range: Vec<u64> = e.blocks_in_range(0, tip).iter().map(|b| b.number).collect();
            assert_eq!(
                range,
                (floor..=tip).collect::<Vec<_>>(),
                "{backend}: ranges start at the floor"
            );
            assert_eq!(
                e.evm.state.compute_state_root(),
                root,
                "{backend}: blocks are not state"
            );
            // Redoing a step (a crash before the floor moved) finds nothing left.
            assert_eq!(
                e.evm.state.prune_blocks(0, floor).unwrap(),
                0,
                "{backend}: idempotent"
            );
            assert_eq!(
                e.block_floor(),
                floor,
                "{backend}: the floor never moves down"
            );

            // The chain goes on; the floor follows the head.
            produce(&mut e);
            while e.prune_history_step(keep, 3).unwrap().is_some() {}
            assert_eq!(
                e.block_floor(),
                floor + 1,
                "{backend}: one more block, one more pruned"
            );
            assert!(
                e.get_block(e.latest_height()).is_some(),
                "{backend}: the head is kept"
            );
        }
    }

    #[test]
    fn index_backfill_stops_at_the_block_floor() {
        for backend in ["sled", "redb"] {
            let mut e = engine(backend);
            for n in 0..10u64 {
                if n % 3 == 0 {
                    transfer(&mut e, n / 3);
                }
                produce(&mut e);
            }
            while e.prune_history_step(4, 100).unwrap().is_some() {}
            let floor = e.block_floor();
            assert!(floor > 0, "{backend}");
            let mut steps = 0;
            while e.backfill_history_index_step(2).unwrap().is_some() {
                steps += 1;
                assert!(steps < 100, "{backend}: backfill must terminate");
            }
            assert_eq!(
                e.history_index_floor(),
                Some(floor),
                "{backend}: indexed down to the floor, not genesis"
            );
        }
    }
}

#[cfg(test)]
mod fork_recovery_tests {
    //! Fork recovery: finality certificates, the tie-break for unfinalized
    //! splits, and the heal signal. Four validators of equal stake (finality
    //! needs 3), two engines with the same genesis that diverge at a height.
    use super::*;
    use crate::finality_cert::{FinalityCertificate, VoteSig};
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine(backend: &str) -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let mut e = Engine::new_with_backend(131071, sub, backend);
        std::mem::forget(dir);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        e.fund_account(addr(9), U256::from(1_000u64) * U256::from(MRSN), 0);
        e
    }
    /// Produce and sign as the round-0 leader, as the node binary does.
    fn produce(e: &mut Engine) -> Block {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        let k = (1..=4u8)
            .map(key)
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .unwrap();
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        let sig = crate::crypto::sign_block_proposal(b.number, b.hash, &k);
        b.proposer_sig = Some(sig);
        e.attach_proposer_sig(b.number, leader, sig);
        b
    }
    /// A transfer from addr(9), so two engines build different blocks.
    fn transfer(e: &mut Engine, nonce: u64, amount: u64) {
        e.submit_tx_unsigned(Transaction {
            from: addr(9),
            to: Some(Address::repeat_byte(0x77)),
            value: U256::from(amount),
            data: Bytes::new(),
            gas_limit: 21_000,
            gas_price: U256::from(2_000_000_000u64),
            nonce,
            chain_id: Some(131071),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
    }
    fn sig(i: u8, height: u64, hash: B256) -> VoteSig {
        let (r, s, y_parity) = crate::crypto::sign_vote(height, hash, &key(i));
        VoteSig { r, s, y_parity }
    }
    /// Validators `who` vote for `(height, hash)` on `e`, with signatures.
    fn vote(e: &mut Engine, who: &[u8], height: u64, hash: B256) {
        for i in who {
            e.record_signed_finality_vote(height, hash, addr(*i), sig(*i, height, hash));
        }
    }
    fn head(e: &Engine) -> (u64, B256, B256) {
        let b = e.block_by_number(e.latest_height()).expect("head").clone();
        (b.number, b.hash, e.evm.state.compute_state_root())
    }

    #[test]
    fn a_quorum_is_kept_as_a_certificate_and_checked_when_applied() {
        for backend in ["sled", "redb"] {
            let mut a = engine(backend);
            let mut b = engine(backend);
            let b1 = produce(&mut a);
            b.import_block(b1.clone());
            assert_eq!(
                a.finality_certificate(1),
                None,
                "{backend}: nothing before finality"
            );
            vote(&mut a, &[1, 2, 3], 1, b1.hash);
            assert_eq!(a.finalized_hash(1), Some(b1.hash), "{backend}");
            let cert = a.finality_certificate(1).expect("certificate kept");
            assert_eq!(cert.block_hash, b1.hash);
            let mut signers = cert.signers();
            signers.sort();
            let mut want = vec![addr(1), addr(2), addr(3)];
            want.sort();
            assert_eq!(signers, want, "{backend}: the three signed votes");

            // Too little stake, a non-validator's signature, junk: refused.
            let two = FinalityCertificate {
                votes: cert.votes[..2].to_vec(),
                ..cert.clone()
            };
            assert_eq!(
                b.apply_finality_certificate(&two),
                CertificateOutcome::Insufficient,
                "{backend}"
            );
            let mut outsider = two.clone();
            outsider.votes.push(sig(8, 1, b1.hash));
            outsider.votes.push(VoteSig {
                r: U256::from(5u64),
                s: U256::from(6u64),
                y_parity: 1,
            });
            assert_eq!(
                b.apply_finality_certificate(&outsider),
                CertificateOutcome::Insufficient,
                "{backend}"
            );
            // Signatures over another hash do not certify this one.
            let forged = FinalityCertificate {
                block_hash: B256::repeat_byte(0xEE),
                ..cert.clone()
            };
            assert_eq!(
                b.apply_finality_certificate(&forged),
                CertificateOutcome::Insufficient,
                "{backend}"
            );
            assert_eq!(
                b.finalized_hash(1),
                None,
                "{backend}: nothing refused was counted"
            );

            assert_eq!(
                b.apply_finality_certificate(&cert),
                CertificateOutcome::Applied,
                "{backend}"
            );
            assert_eq!(b.finalized_hash(1), Some(b1.hash), "{backend}");
            assert_eq!(
                b.apply_finality_certificate(&cert),
                CertificateOutcome::AlreadyFinal,
                "{backend}"
            );
            // b now keeps (and can serve) the certificate too.
            assert!(b.finality_certificate(1).is_some(), "{backend}: passed on");
            let other = FinalityCertificate {
                block_hash: B256::repeat_byte(0xAB),
                ..cert
            };
            assert_eq!(
                b.apply_finality_certificate(&other),
                CertificateOutcome::Conflicts(b1.hash),
                "{backend}"
            );
        }
    }

    #[test]
    fn a_node_that_missed_the_votes_rolls_back_onto_the_finalized_chain() {
        for backend in ["sled", "redb"] {
            let mut a = engine(backend);
            let mut b = engine(backend);
            for _ in 0..3 {
                let blk = produce(&mut a);
                b.import_block(blk);
            }
            assert_eq!(head(&a), head(&b), "{backend}: same chain to here");
            // Height 4 splits: b builds its own block (another transfer).
            let h = a.block_number;
            transfer(&mut a, 0, 1);
            let c4 = produce(&mut a);
            transfer(&mut b, 0, 2);
            let x4 = produce(&mut b);
            assert_ne!(c4.hash, x4.hash);
            let c5 = produce(&mut a);
            // The network (a) finalizes 4 and 5; b saw none of those votes.
            vote(&mut a, &[1, 2, 3], h, c4.hash);
            vote(&mut a, &[1, 2, 3], h + 1, c5.hash);

            // b cannot attach 5 to its 4: it asks for the certificate of 5.
            b.import_block(c5.clone());
            assert_eq!(b.latest_height(), h, "{backend}: still on its own 4");
            assert_eq!(b.wanted_certificate(), Some(h + 1), "{backend}");
            let cert = a.finality_certificate(h + 1).expect("a serves it");
            assert_eq!(
                b.apply_finality_certificate(&cert),
                CertificateOutcome::Applied
            );
            // The next delivery of 5 rolls b back; 4 and 5 then apply.
            b.import_block(c5.clone());
            b.import_block(c4.clone());
            b.import_block(c5.clone());
            assert_eq!(
                head(&b),
                head(&a),
                "{backend}: b follows the finalized chain"
            );
            assert_eq!(b.wanted_certificate(), None, "{backend}");
            assert!(!b.needs_heal(0), "{backend}");
        }
    }

    #[test]
    fn an_unfinalized_split_converges_on_the_lower_hash_on_every_node() {
        for backend in ["sled", "redb"] {
            let mut a = engine(backend);
            let mut b = engine(backend);
            for _ in 0..2 {
                let blk = produce(&mut a);
                b.import_block(blk);
            }
            let h = a.block_number;
            transfer(&mut a, 0, 1);
            let ya = produce(&mut a);
            transfer(&mut b, 0, 2);
            let yb = produce(&mut b);
            // Each side sees the other's proposal; nobody has a quorum.
            a.import_block(yb.clone());
            b.import_block(ya.clone());
            let winner = ya.hash.min(yb.hash);

            // Within the grace period nothing moves.
            assert_eq!(
                a.resolve_unfinalized_split(std::time::Duration::from_secs(3600)),
                None
            );
            assert_eq!(
                b.resolve_unfinalized_split(std::time::Duration::from_secs(3600)),
                None
            );

            let grace = std::time::Duration::ZERO;
            let switched = [
                a.resolve_unfinalized_split(grace),
                b.resolve_unfinalized_split(grace),
            ];
            assert_eq!(
                switched.iter().filter(|s| s.is_some()).count(),
                1,
                "{backend}: exactly the higher hash's holder switches"
            );
            assert_eq!(
                a.block_by_number(h).map(|x| x.hash),
                Some(winner),
                "{backend}"
            );
            assert_eq!(
                b.block_by_number(h).map(|x| x.hash),
                Some(winner),
                "{backend}"
            );
            assert_eq!(
                a.evm.state.compute_state_root(),
                b.evm.state.compute_state_root(),
                "{backend}"
            );
            // Stable: no flip back, on either node.
            assert_eq!(a.resolve_unfinalized_split(grace), None, "{backend}");
            assert_eq!(b.resolve_unfinalized_split(grace), None, "{backend}");
            // And the chain goes on from the winner on both.
            let next = produce(&mut a);
            b.import_block(next);
            assert_eq!(head(&a), head(&b), "{backend}");
        }
    }

    #[test]
    fn the_tie_break_ignores_unsigned_siblings_catch_up_and_heights_without_a_checkpoint() {
        for backend in ["sled", "redb"] {
            // Two engines split at h; `hi` holds the higher hash (the one
            // that would switch) and has seen the lower one.
            let split = || {
                let mut a = engine(backend);
                let mut b = engine(backend);
                let blk = produce(&mut a);
                b.import_block(blk);
                transfer(&mut a, 0, 1);
                let ya = produce(&mut a);
                transfer(&mut b, 0, 2);
                let yb = produce(&mut b);
                if ya.hash > yb.hash { (a, yb) } else { (b, ya) }
            };
            let grace = std::time::Duration::ZERO;

            // A sibling whose proposer signature does not verify: ignored.
            let (mut hi, lo) = split();
            let mut forged = lo.clone();
            forged.proposer_sig = None;
            hi.import_block(forged);
            assert_eq!(
                hi.resolve_unfinalized_split(grace),
                None,
                "{backend}: unsigned"
            );
            assert!(!hi.needs_heal(0), "{backend}");

            // Behind the network but holding the checkpoint (the losing side of
            // a partition is often the shorter branch): it still switches.
            let (mut hi, lo) = split();
            hi.import_block(lo.clone());
            hi.highest_observed_height = hi.latest_height() + 100;
            assert!(
                hi.resolve_unfinalized_split(grace).is_some(),
                "{backend}: behind, still switches"
            );
            assert_eq!(
                hi.block_by_number(lo.number).map(|x| x.hash),
                Some(lo.hash),
                "{backend}"
            );

            // Catching up without a checkpoint (further behind than the
            // rollback window): history, not a split. No switch and no heal,
            // however long it lasts. Closer than that, a node on a branch it
            // cannot undo asks for a heal (the shorter side of a long split).
            let (mut hi, lo) = split();
            hi.import_block(lo.clone());
            hi.checkpoints.clear();
            hi.highest_observed_height = hi.latest_height() + ROLLBACK_WINDOW + 100;
            assert_eq!(
                hi.resolve_unfinalized_split(grace),
                None,
                "{backend}: catching up"
            );
            assert!(!hi.needs_heal(0), "{backend}: no heal while catching up");

            // No checkpoint (a restart since): no switch; a long split asks
            // for a heal, a short one does not.
            let (mut hi, lo) = split();
            hi.import_block(lo.clone());
            hi.checkpoints.clear();
            let h = lo.number;
            assert_eq!(
                hi.resolve_unfinalized_split(std::time::Duration::from_secs(3600)),
                None
            );
            assert!(
                !hi.needs_heal(0),
                "{backend}: within the grace nothing happens"
            );
            assert_eq!(
                hi.resolve_unfinalized_split(grace),
                None,
                "{backend}: cannot switch"
            );
            assert_ne!(
                hi.block_by_number(h).map(|x| x.hash),
                Some(lo.hash),
                "{backend}: stays"
            );
            assert!(hi.needs_heal(0), "{backend}: past ten grace periods, heal");
        }
    }

    #[test]
    fn another_branch_in_sight_asks_for_the_blocks_around_the_fork_point() {
        for backend in ["sled", "redb"] {
            let mut a = engine(backend);
            let mut b = engine(backend);
            for _ in 0..3 {
                let blk = produce(&mut a);
                b.import_block(blk);
            }
            assert_eq!(
                a.fork_probe_height(),
                None,
                "{backend}: one branch, nothing to ask"
            );
            let h = a.block_number;
            transfer(&mut a, 0, 1);
            let a1 = produce(&mut a);
            let a2 = produce(&mut a);
            transfer(&mut b, 0, 2);
            let b1 = produce(&mut b);
            let b2 = produce(&mut b);
            // b sees a's newer block (another branch): it wants the blocks from
            // a little below, and with them learns a's block at the fork point.
            b.import_block(a2.clone());
            let from = b.fork_probe_height().expect("another branch in sight");
            assert!(from <= h, "{backend}: from at or below the fork point");
            for blk in [a1.clone(), a2.clone()] {
                b.import_block(blk);
            }
            assert!(
                b.alt_blocks
                    .get(&h)
                    .is_some_and(|v| v.iter().any(|x| x.hash == a1.hash)),
                "{backend}: sibling known"
            );
            assert_eq!(
                b.block_by_number(h + 1).map(|x| x.hash),
                Some(b2.hash),
                "{backend}: b still on its branch"
            );
            assert_ne!(b1.hash, a1.hash);
        }
    }

    #[test]
    fn finality_overrides_the_tie_break() {
        for backend in ["sled", "redb"] {
            let mut a = engine(backend);
            let mut b = engine(backend);
            let blk = produce(&mut a);
            b.import_block(blk);
            let h = a.block_number;
            transfer(&mut a, 0, 1);
            let ya = produce(&mut a);
            transfer(&mut b, 0, 2);
            let yb = produce(&mut b);
            a.import_block(yb.clone());
            // The network finalized the HIGHER hash: the tie-break must not
            // move a node off it.
            let (hi, lo) = if ya.hash > yb.hash {
                (ya.clone(), yb.clone())
            } else {
                (yb.clone(), ya.clone())
            };
            vote(&mut a, &[1, 2, 3], h, hi.hash);
            let _ = lo;
            assert_eq!(
                a.block_by_number(h).map(|x| x.hash),
                Some(hi.hash),
                "{backend}: finality decided"
            );
            assert_eq!(
                a.resolve_unfinalized_split(std::time::Duration::ZERO),
                None,
                "{backend}"
            );
            assert_eq!(
                a.block_by_number(h).map(|x| x.hash),
                Some(hi.hash),
                "{backend}"
            );
        }
    }

    #[test]
    fn a_node_past_its_checkpoints_asks_for_a_heal() {
        for backend in ["sled", "redb"] {
            let mut a = engine(backend);
            let mut b = engine(backend);
            let blk = produce(&mut a);
            b.import_block(blk);
            let h = a.block_number;
            // b runs off on its own branch for longer than ROLLBACK_WINDOW.
            transfer(&mut b, 0, 2);
            for _ in 0..(ROLLBACK_WINDOW + 2) {
                produce(&mut b);
            }
            transfer(&mut a, 0, 1);
            let c = produce(&mut a);
            assert!(!b.needs_heal(0), "{backend}");
            // The network finalized another block at h: too deep to roll back.
            let cert = {
                vote(&mut a, &[1, 2, 3], h, c.hash);
                a.finality_certificate(h).expect("cert")
            };
            assert_eq!(
                b.apply_finality_certificate(&cert),
                CertificateOutcome::Applied,
                "{backend}"
            );
            assert!(
                b.needs_heal(0),
                "{backend}: past the checkpoints, only a heal helps"
            );
            assert!(!b.needs_heal(3600), "{backend}: not before the delay");
        }
    }
}

#[cfg(test)]
mod agent_delegation_tests {
    use super::*;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine() -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let mut e = Engine::new_with_backend(131071, sub, "redb");
        std::mem::forget(dir);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        e
    }
    fn produce(e: &mut Engine) {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        e.set_local_validator(leader);
        e.execute_block().expect("produce");
    }
    fn call(e: &mut Engine, from: Address, nonce: u64, data: Vec<u8>) {
        e.submit_tx_unsigned(Transaction {
            from,
            to: Some(crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE),
            value: U256::ZERO,
            data: Bytes::from(data),
            gas_limit: 300_000,
            gas_price: U256::from(1u64),
            nonce,
            chain_id: Some(e.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
        produce(e);
    }
    fn set_agent_calldata(agent: Address, expires: u64) -> Vec<u8> {
        let mut d = crate::precompile_abi::set_agent_selector().to_vec();
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(agent.as_slice());
        d.extend_from_slice(&w);
        d.extend_from_slice(&U256::from(expires).to_be_bytes::<32>());
        d
    }
    fn revoke_agent_calldata(agent: Address) -> Vec<u8> {
        let mut d = crate::precompile_abi::revoke_agent_selector().to_vec();
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(agent.as_slice());
        d.extend_from_slice(&w);
        d
    }

    /// An agent's orders and cancels act for the granting account; its
    /// deposits stay its own; nothing resolves before the switch height, after
    /// expiry, or after revocation.
    #[test]
    fn agent_trades_for_the_owner_but_never_moves_its_collateral() {
        let mut e = engine();
        let owner = addr(9);
        let agent = addr(8);
        let ten_k = U256::from(10_000u64) * U256::from(MRSN);
        e.fund_account(owner, ten_k, 0);
        e.fund_account(agent, ten_k, 0);
        e.mersennet_orders_add_market("TST".to_string(), U256::from(1u64), U256::from(1u64));
        let market = 1u64;

        // Switch not reached: setAgent is rejected (state unchanged).
        e.set_agent_delegation_height(5);
        call(&mut e, owner, 0, set_agent_calldata(agent, 0));
        assert!(
            e.orders.state.agents.is_empty(),
            "no grant before the switch"
        );
        // Owner deposits collateral; the agent is a stranger to that account.
        call(
            &mut e,
            owner,
            1,
            crate::precompile_abi::encode_deposit_collateral(U256::from(5_000u64)),
        );
        while e.block_number < 5 {
            produce(&mut e);
        }

        // Grant, expiring at block 40.
        call(&mut e, owner, 2, set_agent_calldata(agent, 40));
        assert_eq!(e.orders.state.agents[&agent].owner, owner);

        // Agent places a resting bid: the order belongs to the owner.
        call(
            &mut e,
            agent,
            0,
            crate::precompile_abi::encode_place_order(
                market,
                true,
                U256::from(100u64),
                U256::from(3u64),
                0,
            ),
        );
        let owners_orders = e.mersennet_orders_open_orders(owner);
        assert_eq!(owners_orders.len(), 1, "order placed for the owner");
        assert!(
            e.mersennet_orders_open_orders(agent).is_empty(),
            "nothing on the agent's own account"
        );
        let order_id = owners_orders[0].id.0;

        // Agent deposit: lands on the AGENT's account, never the owner's.
        let owner_col_before = e
            .orders
            .state
            .accounts
            .get(&owner)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO);
        call(
            &mut e,
            agent,
            1,
            crate::precompile_abi::encode_deposit_collateral(U256::from(7u64)),
        );
        let owner_col_after = e
            .orders
            .state
            .accounts
            .get(&owner)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO);
        assert_eq!(
            owner_col_before, owner_col_after,
            "agent deposit must not touch the owner"
        );
        assert_eq!(
            e.orders
                .state
                .accounts
                .get(&agent)
                .map(|a| a.collateral)
                .unwrap_or(U256::ZERO),
            U256::from(7u64)
        );

        // Agent cancels the owner's order.
        call(
            &mut e,
            agent,
            2,
            crate::precompile_abi::encode_cancel_order(order_id),
        );
        assert!(
            e.mersennet_orders_open_orders(owner).is_empty(),
            "cancelled through the agent"
        );

        // An agent key cannot itself grant agents.
        call(&mut e, agent, 3, set_agent_calldata(addr(7), 0));
        assert!(!e.orders.state.agents.contains_key(&addr(7)));

        // Revoked: the agent's next order is its own (and fails margin — it has 7 units).
        call(&mut e, owner, 3, revoke_agent_calldata(agent));
        assert!(!e.orders.state.agents.contains_key(&agent));
        call(
            &mut e,
            agent,
            4,
            crate::precompile_abi::encode_place_order(
                market,
                true,
                U256::from(100u64),
                U256::from(3u64),
                0,
            ),
        );
        assert!(
            e.mersennet_orders_open_orders(owner).is_empty(),
            "no longer acts for the owner"
        );

        // Re-grant with a short expiry, then let it lapse.
        let h = e.block_number;
        call(&mut e, owner, 4, set_agent_calldata(agent, h + 2));
        while e.block_number <= h + 3 {
            produce(&mut e);
        }
        call(
            &mut e,
            agent,
            5,
            crate::precompile_abi::encode_place_order(
                market,
                true,
                U256::from(100u64),
                U256::from(3u64),
                0,
            ),
        );
        assert!(
            e.mersennet_orders_open_orders(owner).is_empty(),
            "expired grant does not resolve"
        );
    }

    /// Grants survive a restart on both storage backends and leave the state
    /// root untouched while there are none.
    #[test]
    fn agent_grants_persist_and_are_root_neutral_when_empty() {
        for backend in ["sled", "redb"] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("engine");
            std::fs::create_dir_all(&path).unwrap();
            let build = |p: &std::path::Path| {
                let mut e = Engine::new_with_backend(131071, p, backend);
                for i in 1..=4u8 {
                    e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                        .unwrap();
                }
                e.set_agent_delegation_height(1);
                e
            };
            let mut e = build(&path);
            let owner = addr(9);
            let agent = addr(8);
            e.fund_account(owner, U256::from(10u64) * U256::from(MRSN), 0);
            produce(&mut e);
            let root_before = e.evm.state.compute_state_root();
            e.evm.state.flush().unwrap();
            // Empty grants: a commit does not add a key to the state.
            assert_eq!(
                e.evm.state.compute_state_root(),
                root_before,
                "{backend}: no agents, same root"
            );
            call(&mut e, owner, 0, set_agent_calldata(agent, 0));
            assert_eq!(e.orders.state.agents[&agent].owner, owner);
            e.evm.state.flush().unwrap();
            drop(e); // release the sled lock before reopening
            let reopened = build(&path);
            assert_eq!(
                reopened.orders.state.agents.get(&agent).map(|g| g.owner),
                Some(owner),
                "{backend}: grant restored"
            );
        }
    }
}

#[cfg(test)]
mod price_scale_tests {
    use super::*;
    use crate::mersennet_orders::MarketId;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine_at(path: &std::path::Path, backend: &str) -> Engine {
        let mut e = Engine::new_with_backend(131071, path, backend);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        e.set_price_rescale(12, vec![(1, 100)]);
        e
    }
    /// Produce as the elected leader and sign like the node does, so a
    /// follower's `import_block` authenticates the proposer.
    fn produce(e: &mut Engine) -> Block {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        let k = (1u8..=4)
            .map(key)
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .expect("leader key");
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        let (r, s_, v) = crate::crypto::sign_block_proposal(b.number, b.hash, &k);
        b.proposer_sig = Some((r, s_, v));
        if let Some(last) = e.chain.last_mut()
            && last.number == b.number
        {
            *last = b.clone();
        }
        b
    }
    fn call(e: &mut Engine, from: Address, nonce: u64, data: Vec<u8>) {
        e.submit_tx_unsigned(Transaction {
            from,
            to: Some(crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE),
            value: U256::ZERO,
            data: Bytes::from(data),
            gas_limit: 300_000,
            gas_price: U256::from(1u64),
            nonce,
            chain_id: Some(e.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
    }

    /// At the switch height every price of the market is multiplied, and
    /// nothing a user can observe changes: entry prices in human terms, the
    /// shape of the book, equity, and the PnL of the next fill. A follower
    /// importing the producer's blocks computes the same roots across the
    /// switch, and the scale survives a restart on both backends.
    #[test]
    fn rescale_at_the_switch_keeps_human_prices_and_equity() {
        for backend in ["sled", "redb"] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("p");
            std::fs::create_dir_all(&path).unwrap();
            let mut p = engine_at(&path, backend);
            let cdir = tempdir().unwrap();
            let cpath = cdir.path().join("c");
            std::fs::create_dir_all(&cpath).unwrap();
            let mut c = engine_at(&cpath, backend);
            let alice = addr(9);
            let bob = addr(8);
            for e in [&mut p, &mut c] {
                e.fund_account(alice, U256::from(10_000u64) * U256::from(MRSN), 0);
                e.fund_account(bob, U256::from(10_000u64) * U256::from(MRSN), 0);
                e.mersennet_orders_add_market(
                    "MRSN".to_string(),
                    U256::from(1u64),
                    U256::from(1u64),
                );
            }
            let m = MarketId(1);
            // Deposit, then Alice buys 4 from Bob at 115 and Bob rests an ask at 117.
            call(
                &mut p,
                alice,
                0,
                crate::precompile_abi::encode_deposit_collateral(U256::from(100_000u64)),
            );
            call(
                &mut p,
                bob,
                0,
                crate::precompile_abi::encode_deposit_collateral(U256::from(100_000u64)),
            );
            call(
                &mut p,
                bob,
                1,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(115u64),
                    U256::from(4u64),
                    0,
                ),
            );
            call(
                &mut p,
                alice,
                1,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(115u64),
                    U256::from(4u64),
                    0,
                ),
            );
            call(
                &mut p,
                bob,
                2,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(117u64),
                    U256::from(2u64),
                    0,
                ),
            );
            let mut blocks = Vec::new();
            while p.block_number < 12 {
                blocks.push(produce(&mut p));
            }
            // Height 12 has not been produced yet: still scale 1.
            assert_eq!(p.orders.state.price_scale(m), 1);
            let pos_before = p.orders.state.accounts[&alice].positions[&m].clone();
            assert_eq!(pos_before.size, 4);
            assert_eq!(pos_before.entry_price, U256::from(115u64));
            let book_before = p.mersennet_orders_order_book(m).unwrap();

            // Block 12: the switch. Bob's realized PnL on a later close must be in
            // collateral units, not ×100.
            blocks.push(produce(&mut p)); // block 12 → rescale applied before its txs
            assert_eq!(
                p.orders.state.price_scale(m),
                100,
                "{backend}: scale switched at 12"
            );
            let pos_after = p.orders.state.accounts[&alice].positions[&m].clone();
            assert_eq!(pos_after.size, 4);
            assert_eq!(
                pos_after.entry_price,
                U256::from(11_500u64),
                "{backend}: entry price ×100"
            );
            let book_after = p.mersennet_orders_order_book(m).unwrap();
            assert_eq!(book_after.asks.len(), book_before.asks.len());
            assert_eq!(p.orders.state.markets[&m].last_price, U256::from(11_500u64));

            // Bob bids 116.00 (below his own resting 117.00 ask, so no self-match); Alice sells her 4 into it.
            call(
                &mut p,
                bob,
                3,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(11_600u64),
                    U256::from(4u64),
                    0,
                ),
            );
            call(
                &mut p,
                alice,
                2,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(11_600u64),
                    U256::from(4u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            let pos_closed = &p.orders.state.accounts[&alice].positions[&m];
            assert_eq!(pos_closed.size, 0);
            // 4 × (116 − 115) = 4 collateral units — not 400.
            assert_eq!(
                pos_closed.realized_pnl, 4,
                "{backend}: realized PnL in collateral units"
            );

            // Follower imports everything and agrees on every root, including across the switch.
            for b in &blocks {
                c.import_block(b.clone());
                assert_eq!(
                    c.latest_height(),
                    b.number,
                    "{backend}: imported #{}",
                    b.number
                );
            }
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "{backend}: roots agree after the switch"
            );
            assert_eq!(c.orders.state.price_scale(m), 100);

            // Restart: the scale is restored.
            p.evm.state.flush().unwrap();
            drop(p);
            let reopened = engine_at(&path, backend);
            assert_eq!(
                reopened.orders.state.price_scale(m),
                100,
                "{backend}: scale persisted"
            );
            assert_eq!(
                reopened.orders.state.accounts[&bob].positions[&m].size, 0,
                "{backend}: bob sold 4 at 115 and bought 4 at 116 — flat"
            );
        }
    }
}

#[cfg(test)]
mod frame_caller_tests {
    use super::*;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine() -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let mut e = Engine::new_with_backend(131071, sub, "redb");
        std::mem::forget(dir);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        e
    }
    /// The tests here set the process-wide precompile switches (frame
    /// caller, rollback): one at a time.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Submit an unsigned transaction and produce the block as its elected
    /// leader, signed as the node binary signs it (so it imports elsewhere).
    fn tx_signed_block(
        e: &mut Engine,
        from: Address,
        to: Option<Address>,
        nonce: u64,
        data: Vec<u8>,
    ) -> Block {
        e.submit_tx_unsigned(Transaction {
            from,
            to,
            value: U256::ZERO,
            data: Bytes::from(data),
            gas_limit: 400_000,
            gas_price: U256::from(2_000_000_000u64),
            nonce,
            chain_id: Some(e.chain_id),
            ..Default::default()
        })
        .expect("tx accepted");
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        let k = (1..=4u8)
            .map(key)
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .expect("leader key");
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        b.proposer_sig = Some(crate::crypto::sign_block_proposal(b.number, b.hash, &k));
        b
    }

    fn produce(e: &mut Engine) {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        e.set_local_validator(leader);
        e.execute_block().expect("produce");
    }
    fn tx(e: &mut Engine, from: Address, to: Option<Address>, nonce: u64, data: Vec<u8>) {
        e.submit_tx_unsigned(Transaction {
            from,
            to,
            value: U256::ZERO,
            data: Bytes::from(data),
            gas_limit: 400_000,
            gas_price: U256::from(1u64),
            nonce,
            chain_id: Some(e.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
        produce(e);
    }

    /// A contract that forwards its calldata to the orders precompile with
    /// CALL and returns whatever comes back (success flag ignored):
    ///   CALLDATACOPY(0,0,cds); CALL(gas, 0x100, 0, 0, cds, 0, 0); POP;
    ///   RETURNDATACOPY(0,0,rds); RETURN(0, rds)
    const FORWARDER_RUNTIME: &str =
        "3660006000376000600036600060006101005af1503d600060003e3d6000f3";
    fn forwarder_deploy_code() -> Vec<u8> {
        let runtime = hex::decode(FORWARDER_RUNTIME).unwrap();
        assert_eq!(runtime.len(), 31);
        // PUSH1 len DUP1 PUSH1 11 PUSH1 0 CODECOPY PUSH1 0 RETURN  (11 bytes)
        let mut init = vec![
            0x60,
            runtime.len() as u8,
            0x80,
            0x60,
            0x0b,
            0x60,
            0x00,
            0x39,
            0x60,
            0x00,
            0xf3,
        ];
        init.extend_from_slice(&runtime);
        init
    }

    /// Before the switch a contract calling the precompile acts as the
    /// transaction origin (legacy); from the switch it acts as itself.
    #[test]
    fn contracts_act_as_themselves_from_the_frame_caller_switch() {
        let _serial = serial();
        let mut e = engine();
        let user = addr(9);
        e.fund_account(user, U256::from(10u64) * U256::from(MRSN), 0);
        e.mersennet_orders_add_market("TST".to_string(), U256::from(1u64), U256::from(1u64));
        // The forwarder lands at user.create(0); give it a balance before it exists.
        let proxy = user.create(0);
        e.fund_account(proxy, U256::from(1u64) * U256::from(MRSN), 0);
        tx(&mut e, user, None, 0, forwarder_deploy_code());
        assert!(!e.get_code(proxy).unwrap().is_empty(), "forwarder deployed");
        let proxy_bal0 = e.get_balance(proxy).unwrap();

        // Switch at block 6. Blocks 1..=5 are legacy.
        e.set_frame_caller_height(6);
        let deposit = crate::precompile_abi::encode_deposit_collateral(U256::from(500u64));

        // Legacy: the deposit routed through the contract debits and credits the USER.
        let user_bal0 = e.get_balance(user).unwrap();
        tx(&mut e, user, Some(proxy), 1, deposit.clone());
        let user_col = e
            .orders
            .state
            .accounts
            .get(&user)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO);
        assert_eq!(
            user_col,
            U256::from(500u64),
            "legacy: the origin's account is credited"
        );
        assert!(
            !e.orders.state.accounts.contains_key(&proxy),
            "legacy: the contract has no account"
        );
        assert_eq!(
            e.get_balance(proxy).unwrap(),
            proxy_bal0,
            "legacy: the contract's balance is untouched"
        );
        assert!(user_bal0 - e.get_balance(user).unwrap() >= U256::from(500u64));

        while e.block_number < 6 {
            produce(&mut e);
        }

        // Switch: the same call credits the CONTRACT and debits its own balance.
        tx(&mut e, user, Some(proxy), 2, deposit);
        let proxy_col = e
            .orders
            .state
            .accounts
            .get(&proxy)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO);
        assert_eq!(
            proxy_col,
            U256::from(500u64),
            "switch: the contract owns the account"
        );
        assert_eq!(
            e.get_balance(proxy).unwrap(),
            proxy_bal0 - U256::from(500u64),
            "switch: escrowed from the contract"
        );
        let user_col_after = e
            .orders
            .state
            .accounts
            .get(&user)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO);
        assert_eq!(
            user_col_after,
            U256::from(500u64),
            "switch: the user's account is not touched by the contract"
        );

        // A direct transaction still acts as its signer.
        tx(
            &mut e,
            user,
            Some(crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE),
            3,
            crate::precompile_abi::encode_deposit_collateral(U256::from(7u64)),
        );
        let user_col_direct = e
            .orders
            .state
            .accounts
            .get(&user)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO);
        assert_eq!(user_col_direct, U256::from(507u64));
        assert_eq!(e.mersennet_orders_open_orders(proxy).len(), 0);
    }

    /// Runtime that forwards its calldata to `target` with CALL and then,
    /// whatever the call did, RETURNs (`fail = false`) or REVERTs with the
    /// returned data.
    fn calling_runtime(target: Address, fail: bool) -> Vec<u8> {
        let mut code = hex::decode("366000600037600060003660006000").unwrap();
        code.push(0x73); // PUSH20 target
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&hex::decode("5af1503d600060003e3d6000").unwrap());
        code.push(if fail { 0xfd } else { 0xf3 });
        code
    }

    fn deploy_code(runtime: &[u8]) -> Vec<u8> {
        let mut init = vec![
            0x60,
            runtime.len() as u8,
            0x80,
            0x60,
            0x0b,
            0x60,
            0x00,
            0x39,
            0x60,
            0x00,
            0xf3,
        ];
        init.extend_from_slice(runtime);
        init
    }

    /// From the switch, a call frame that reverts also undoes what the CLOB
    /// and staking precompiles did inside it, and the events they recorded,
    /// as the EVM undoes its own state; a frame that succeeds keeps them,
    /// and a transaction calling a precompile directly works as before.
    #[test]
    fn a_reverted_call_undoes_the_precompile_changes_made_inside_it() {
        let _serial = serial();
        let mut e = engine();
        let user = addr(9);
        let mrsn = |n: u64| U256::from(n) * U256::from(MRSN);
        e.fund_account(user, mrsn(1_000), 0);
        let orders = crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE;
        let staking = crate::precompile_abi::STAKING_PRECOMPILE;
        // Contracts at the user's nonces 0..=3, funded before they exist.
        let reverting = user.create(0);
        let keeping = user.create(1);
        let outer = user.create(2);
        let staking_reverting = user.create(3);
        let staking_keeping = user.create(4);
        for a in [
            reverting,
            keeping,
            outer,
            staking_reverting,
            staking_keeping,
        ] {
            e.fund_account(a, mrsn(100), 0);
        }
        tx(
            &mut e,
            user,
            None,
            0,
            deploy_code(&calling_runtime(orders, true)),
        );
        tx(
            &mut e,
            user,
            None,
            1,
            deploy_code(&calling_runtime(orders, false)),
        );
        tx(
            &mut e,
            user,
            None,
            2,
            deploy_code(&calling_runtime(reverting, false)),
        );
        tx(
            &mut e,
            user,
            None,
            3,
            deploy_code(&calling_runtime(staking, true)),
        );
        tx(
            &mut e,
            user,
            None,
            4,
            deploy_code(&calling_runtime(staking, false)),
        );
        for a in [
            reverting,
            keeping,
            outer,
            staking_reverting,
            staking_keeping,
        ] {
            assert!(!e.get_code(a).unwrap().is_empty(), "deployed");
        }
        let v5 = addr(5);
        e.set_validator_set_params(crate::staking::ValidatorSetParams {
            activation_height: 1,
            ..Default::default()
        });
        e.orders
            .state
            .staking
            .register_validator(Address::repeat_byte(0x55), v5, mrsn(1_000), 0, 1)
            .unwrap();
        let col = |e: &Engine, a: Address| {
            e.orders
                .state
                .accounts
                .get(&a)
                .map(|x| x.collateral)
                .unwrap_or(U256::ZERO)
        };
        let deposited_in_last_block = |e: &Engine| {
            let b = e.block_number - 1;
            e.domain_events_in_range(b, b, None, Some("collateral_deposited"))
                .len()
        };
        let deposit = crate::precompile_abi::encode_deposit_collateral(U256::from(500u64));
        let mut delegate = crate::precompile_abi::delegate_selector().to_vec();
        delegate.extend_from_slice(&crate::precompile_abi::encode_u256(U256::from_be_slice(
            v5.as_slice(),
        )));
        delegate.extend_from_slice(&crate::precompile_abi::encode_u256(mrsn(10)));

        e.set_frame_caller_height(1);
        // Before the switch the precompile's change outlives the revert.
        tx(&mut e, user, Some(reverting), 5, deposit.clone());
        assert_eq!(col(&e, reverting), U256::from(500u64), "before the switch");

        let from = e.block_number;
        e.set_precompile_rollback_height(from);
        let escrow0 = e.get_balance(orders).unwrap();
        let reverting_bal0 = e.get_balance(reverting).unwrap();

        // 1. The contract deposits, then reverts: nothing stays.
        tx(&mut e, user, Some(reverting), 6, deposit.clone());
        assert_eq!(
            col(&e, reverting),
            U256::from(500u64),
            "only the earlier deposit"
        );
        assert_eq!(e.get_balance(reverting).unwrap(), reverting_bal0);
        assert_eq!(e.get_balance(orders).unwrap(), escrow0);
        assert_eq!(deposited_in_last_block(&e), 0, "no event either");

        // 2. An inner call deposits and reverts inside a transaction that
        //    succeeds: the inner frame's change is undone.
        tx(&mut e, user, Some(outer), 7, deposit.clone());
        assert_eq!(col(&e, reverting), U256::from(500u64), "inner frame undone");
        assert_eq!(e.get_balance(orders).unwrap(), escrow0);

        // 3. A contract that succeeds keeps its deposit, paid from its balance.
        let keeping_bal0 = e.get_balance(keeping).unwrap();
        tx(&mut e, user, Some(keeping), 8, deposit.clone());
        assert_eq!(col(&e, keeping), U256::from(500u64));
        assert_eq!(
            e.get_balance(keeping).unwrap(),
            keeping_bal0 - U256::from(500u64)
        );
        assert_eq!(e.get_balance(orders).unwrap(), escrow0 + U256::from(500u64));
        assert_eq!(deposited_in_last_block(&e), 1);

        // 4. The staking precompile too: a delegation in a reverted frame is undone.
        let staking_escrow0 = e.get_balance(staking).unwrap();
        tx(&mut e, user, Some(staking_reverting), 9, delegate.clone());
        assert_eq!(e.orders.state.staking.delegated_total(v5), U256::ZERO);
        assert_eq!(e.get_balance(staking).unwrap(), staking_escrow0);
        assert_eq!(e.get_balance(staking_reverting).unwrap(), mrsn(100));
        // ... and kept when the frame succeeds.
        tx(&mut e, user, Some(staking_keeping), 10, delegate);
        assert_eq!(e.orders.state.staking.delegated_total(v5), mrsn(10));
        assert_eq!(e.get_balance(staking).unwrap(), staking_escrow0 + mrsn(10));

        // 5. A direct transaction to the precompile works as before.
        tx(&mut e, user, Some(orders), 11, deposit);
        assert_eq!(col(&e, user), U256::from(500u64));
        e.set_precompile_rollback_height(0);
    }

    /// Producer and importer agree on the state across reverted contract
    /// calls into the precompiles from the switch.
    #[test]
    fn producer_and_importer_agree_on_reverted_precompile_calls() {
        let _serial = serial();
        let user = addr(9);
        let mrsn = |n: u64| U256::from(n) * U256::from(MRSN);
        let orders = crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE;
        let reverting = user.create(0);
        let outer = user.create(1);
        let setup = || {
            let mut e = engine();
            e.fund_account(user, mrsn(1_000), 0);
            for a in [reverting, outer] {
                e.fund_account(a, mrsn(100), 0);
            }
            e
        };
        let mut p = setup();
        let mut c = setup();
        p.set_frame_caller_height(1);
        p.set_precompile_rollback_height(3);
        let deposit = crate::precompile_abi::encode_deposit_collateral(U256::from(500u64));
        let calls: Vec<(Option<Address>, Vec<u8>)> = vec![
            (None, deploy_code(&calling_runtime(orders, true))),
            (None, deploy_code(&calling_runtime(reverting, false))),
            (Some(reverting), deposit.clone()),
            (Some(outer), deposit.clone()),
            (Some(orders), deposit),
        ];
        for (nonce, (to, data)) in calls.into_iter().enumerate() {
            let b = tx_signed_block(&mut p, user, to, nonce as u64, data);
            c.import_block(b.clone());
            assert_eq!(c.latest_height(), b.number, "imported #{}", b.number);
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "state roots agree at #{}",
                b.number
            );
            assert_eq!(c.orders.state.accounts.len(), p.orders.state.accounts.len());
        }
        p.set_precompile_rollback_height(0);
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;
    use crate::mersennet_orders::MarketId;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine_at(path: &std::path::Path, backend: &str) -> Engine {
        let mut e = Engine::new_with_backend(131071, path, backend);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        // Switch at block 10: MRSN units, settlement, 10x initial margin.
        e.set_settlement_params(10, 1000, 0);
        e
    }
    fn produce(e: &mut Engine) -> Block {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        let k = (1u8..=4)
            .map(key)
            .find(|k| crate::crypto::address_from_signing_key(k) == leader)
            .expect("leader key");
        e.set_local_validator(leader);
        let mut b = e.execute_block().expect("produce");
        b.proposer = leader;
        b.coinbase = leader;
        b.consensus.proposer = leader;
        let (r, s_, v) = crate::crypto::sign_block_proposal(b.number, b.hash, &k);
        b.proposer_sig = Some((r, s_, v));
        if let Some(last) = e.chain.last_mut()
            && last.number == b.number
        {
            *last = b.clone();
        }
        b
    }
    fn call(e: &mut Engine, from: Address, nonce: u64, data: Vec<u8>) {
        e.submit_tx_unsigned(Transaction {
            from,
            to: Some(crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE),
            value: U256::ZERO,
            data: Bytes::from(data),
            gas_limit: 300_000,
            gas_price: U256::from(1u64),
            nonce,
            chain_id: Some(e.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
    }
    fn col(e: &Engine, a: Address) -> U256 {
        e.orders
            .state
            .accounts
            .get(&a)
            .map(|x| x.collateral)
            .unwrap_or(U256::ZERO)
    }

    /// Before the switch a unit is a wei and PnL never reaches collateral.
    /// From the switch: deposits escrow 1e18 wei per unit, old balances are
    /// divided by 1e18 once, a closed position pays its PnL into collateral
    /// (zero-sum), a loss beyond collateral becomes bad debt, withdrawals pay
    /// 1e18 wei per unit, and a 10x-leverage order is refused. A follower
    /// importing the producer's blocks agrees on every root; the migration
    /// flag and bad debt survive a restart on both backends.
    #[test]
    fn settlement_switch_units_pnl_margin_and_agreement() {
        for backend in ["sled", "redb"] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("p");
            std::fs::create_dir_all(&path).unwrap();
            let cdir = tempdir().unwrap();
            let cpath = cdir.path().join("c");
            std::fs::create_dir_all(&cpath).unwrap();
            let mut p = engine_at(&path, backend);
            let mut c = engine_at(&cpath, backend);
            let alice = addr(9);
            let bob = addr(8);
            let escrow = crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE;
            for e in [&mut p, &mut c] {
                e.fund_account(alice, U256::from(1_000u64) * U256::from(MRSN), 0);
                e.fund_account(bob, U256::from(1_000u64) * U256::from(MRSN), 0);
                e.mersennet_orders_add_market(
                    "MRSN".to_string(),
                    U256::from(1u64),
                    U256::from(1u64),
                );
            }
            let m = MarketId(1);
            let mut blocks = Vec::new();

            // Legacy: alice deposits 3e18 "units" (= 3 MRSN of wei), bob 2e18.
            call(
                &mut p,
                alice,
                0,
                crate::precompile_abi::encode_deposit_collateral(
                    U256::from(3u64) * U256::from(MRSN),
                ),
            );
            call(
                &mut p,
                bob,
                0,
                crate::precompile_abi::encode_deposit_collateral(
                    U256::from(2u64) * U256::from(MRSN),
                ),
            );
            blocks.push(produce(&mut p));
            assert_eq!(
                col(&p, alice),
                U256::from(3u64) * U256::from(MRSN),
                "{backend}: legacy units are wei"
            );
            assert_eq!(
                p.get_balance(escrow).unwrap(),
                U256::from(5u64) * U256::from(MRSN)
            );
            // Legacy fill: bob sells 2 @ 100 to alice, alice closes at 110 → nothing settles.
            call(
                &mut p,
                bob,
                1,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(100u64),
                    U256::from(2u64),
                    0,
                ),
            );
            call(
                &mut p,
                alice,
                1,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(100u64),
                    U256::from(2u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            call(
                &mut p,
                bob,
                2,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(110u64),
                    U256::from(2u64),
                    0,
                ),
            );
            call(
                &mut p,
                alice,
                2,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(110u64),
                    U256::from(2u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            assert_eq!(
                col(&p, alice),
                U256::from(3u64) * U256::from(MRSN),
                "{backend}: legacy: PnL not settled"
            );
            assert_eq!(
                p.orders.state.accounts[&alice].positions[&m].realized_pnl,
                20
            );
            while p.block_number < 10 {
                blocks.push(produce(&mut p));
            }
            assert!(!p.orders.state.units_migrated);

            // Block 10: the switch. Balances ÷1e18 → alice 3, bob 2; PnL history ÷1e18 → 0.
            blocks.push(produce(&mut p));
            assert!(
                p.orders.state.units_migrated,
                "{backend}: migrated at the switch"
            );
            assert_eq!(col(&p, alice), U256::from(3u64));
            assert_eq!(col(&p, bob), U256::from(2u64));
            assert_eq!(
                p.orders.state.accounts[&alice].positions[&m].realized_pnl,
                0
            );
            assert_eq!(
                p.orders.state.initial_margin_bps, 1000,
                "{backend}: margin armed"
            );
            // Escrow still holds the 5e18 wei that back 5 units.
            assert_eq!(
                p.get_balance(escrow).unwrap(),
                U256::from(5u64) * U256::from(MRSN)
            );

            // Deposit 300 MRSN each → 300 units, 300e18 wei escrowed per account.
            let alice_bal = p.get_balance(alice).unwrap();
            call(
                &mut p,
                alice,
                3,
                crate::precompile_abi::encode_deposit_collateral(U256::from(300u64)),
            );
            call(
                &mut p,
                bob,
                3,
                crate::precompile_abi::encode_deposit_collateral(U256::from(300u64)),
            );
            blocks.push(produce(&mut p));
            assert_eq!(col(&p, alice), U256::from(303u64), "{backend}: MRSN units");
            assert_eq!(col(&p, bob), U256::from(302u64));
            assert!(
                alice_bal - p.get_balance(alice).unwrap() >= U256::from(300u64) * U256::from(MRSN),
                "{backend}: 1e18 wei per unit escrowed"
            );
            assert_eq!(
                p.get_balance(escrow).unwrap(),
                U256::from(605u64) * U256::from(MRSN)
            );

            // 10x initial margin: 303 units allow at most 3,030 notional.
            call(
                &mut p,
                bob,
                4,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(100u64),
                    U256::from(10u64),
                    0,
                ),
            ); // 1,000 → needs 100 ≤ 302
            call(
                &mut p,
                alice,
                4,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(100u64),
                    U256::from(40u64),
                    0,
                ),
            ); // 4,000 → needs 400 > 303 → refused
            blocks.push(produce(&mut p));
            assert_eq!(
                p.orders.state.accounts[&alice]
                    .positions
                    .get(&m)
                    .map(|x| x.size)
                    .unwrap_or(0),
                0,
                "{backend}: over-leveraged order refused"
            );
            call(
                &mut p,
                alice,
                5,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(100u64),
                    U256::from(10u64),
                    0,
                ),
            ); // 1,000 → fills bob's 10
            blocks.push(produce(&mut p));
            assert_eq!(p.orders.state.accounts[&alice].positions[&m].size, 10);
            assert_eq!(p.orders.state.accounts[&bob].positions[&m].size, -10);

            // Alice closes 10 @ 105 into bob's bid: +50 for alice, −50 for bob, zero-sum.
            call(
                &mut p,
                bob,
                5,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(105u64),
                    U256::from(10u64),
                    0,
                ),
            );
            call(
                &mut p,
                alice,
                6,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(105u64),
                    U256::from(10u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            assert_eq!(
                col(&p, alice),
                U256::from(353u64),
                "{backend}: winner credited (alice realized {} · bob col {} · current_height {} · settlement_height {} · alice pos {:?})",
                p.orders.state.accounts[&alice].positions[&m].realized_pnl,
                col(&p, bob),
                p.orders.state.current_height,
                p.orders.state.settlement_height,
                p.orders.state.accounts[&alice].positions[&m].size
            );
            assert_eq!(col(&p, bob), U256::from(252u64), "{backend}: loser debited");
            assert_eq!(p.orders.state.accounts[&bob].positions[&m].size, 0);
            assert_eq!(p.orders.state.bad_debt, U256::ZERO);

            // Bob shorts 10 @ 100 again to alice; the market runs to 200 and bob buys
            // back: his 1,000 loss exceeds 252 units → 0 collateral, 748 bad debt.
            call(
                &mut p,
                bob,
                6,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(100u64),
                    U256::from(10u64),
                    0,
                ),
            );
            call(
                &mut p,
                alice,
                7,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(100u64),
                    U256::from(10u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            assert_eq!(p.orders.state.accounts[&bob].positions[&m].size, -10);
            call(
                &mut p,
                alice,
                8,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(200u64),
                    U256::from(10u64),
                    0,
                ),
            ); // resting ask
            call(
                &mut p,
                bob,
                7,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(200u64),
                    U256::from(10u64),
                    0,
                ),
            ); // 2,000 → needs 200 ≤ 252
            blocks.push(produce(&mut p));
            assert_eq!(col(&p, bob), U256::ZERO, "{backend}: loss wipes bob");
            assert_eq!(
                p.orders.state.bad_debt,
                U256::from(748u64),
                "{backend}: uncovered loss booked"
            );
            assert_eq!(
                col(&p, alice),
                U256::from(353u64 + 1000u64),
                "{backend}: alice's gain is credited in full"
            );

            // Self-trade prevention: alice rests an ask 5 @ 300 then bids 5 @ 300 —
            // her ask is cancelled, the bid rests, no fill, position unchanged.
            let pos_before = p.orders.state.accounts[&alice].positions[&m].size;
            call(
                &mut p,
                alice,
                9,
                crate::precompile_abi::encode_place_order(
                    1,
                    false,
                    U256::from(300u64),
                    U256::from(5u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            call(
                &mut p,
                alice,
                10,
                crate::precompile_abi::encode_place_order(
                    1,
                    true,
                    U256::from(300u64),
                    U256::from(5u64),
                    0,
                ),
            );
            blocks.push(produce(&mut p));
            let open: Vec<_> = p.mersennet_orders_open_orders(alice);
            assert_eq!(
                open.len(),
                1,
                "{backend}: the resting ask was cancelled, the bid rests"
            );
            assert!(matches!(open[0].side, crate::mersennet_orders::Side::Buy));
            assert_eq!(
                p.orders.state.accounts[&alice].positions[&m].size, pos_before,
                "{backend}: no self fill"
            );
            call(
                &mut p,
                alice,
                11,
                crate::precompile_abi::encode_cancel_order(open[0].id.0),
            );
            blocks.push(produce(&mut p));

            // Withdraw 100 units → 100e18 wei back.
            let before = p.get_balance(alice).unwrap();
            call(
                &mut p,
                alice,
                12,
                crate::precompile_abi::encode_withdraw_collateral(U256::from(100u64)),
            );
            blocks.push(produce(&mut p));
            assert_eq!(col(&p, alice), U256::from(1_253u64));
            assert!(
                p.get_balance(alice).unwrap() - before > U256::from(99u64) * U256::from(MRSN),
                "{backend}: 1e18 wei per unit paid"
            );

            // Follower agreement across the switch.
            for b in &blocks {
                c.import_block(b.clone());
                assert_eq!(
                    c.latest_height(),
                    b.number,
                    "{backend}: imported #{}",
                    b.number
                );
            }
            assert_eq!(
                c.evm.state.compute_state_root(),
                p.evm.state.compute_state_root(),
                "{backend}: roots agree"
            );
            assert!(c.orders.state.units_migrated);
            assert_eq!(c.orders.state.bad_debt, U256::from(748u64));

            // Restart: migration flag, bad debt and margin survive.
            p.evm.state.flush().unwrap();
            drop(p);
            let reopened = engine_at(&path, backend);
            assert!(
                reopened.orders.state.units_migrated,
                "{backend}: flag persisted"
            );
            assert_eq!(
                reopened.orders.state.bad_debt,
                U256::from(748u64),
                "{backend}: bad debt persisted"
            );
            assert_eq!(
                reopened.orders.state.initial_margin_bps, 1000,
                "{backend}: margin re-armed on restart"
            );
        }
    }
}

#[cfg(test)]
mod liquidation_tests {
    use super::*;
    use crate::mersennet_orders::MarketId;
    use revm::primitives::{Address, U256};
    use tempfile::tempdir;

    const MRSN: u64 = 1_000_000_000_000_000_000;
    fn key(i: u8) -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_bytes(&[i; 32].into()).unwrap()
    }
    fn addr(i: u8) -> Address {
        crate::crypto::address_from_signing_key(&key(i))
    }
    fn engine() -> Engine {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("engine");
        std::fs::create_dir_all(&sub).unwrap();
        let mut e = Engine::new_with_backend(131071, sub, "redb");
        std::mem::forget(dir);
        for i in 1..=4u8 {
            e.add_validator(addr(i), U256::from(1_000_000u64) * U256::from(MRSN))
                .unwrap();
        }
        // Settlement from block 1: MRSN units, 10% initial, 5% maintenance.
        e.set_settlement_params(1, 1000, 500);
        e
    }
    fn produce(e: &mut Engine) {
        let leader = e.leader_for_height(e.block_number, 0).expect("leader");
        e.set_local_validator(leader);
        e.execute_block().expect("produce");
    }
    fn call(e: &mut Engine, from: Address, nonce: u64, data: Vec<u8>) {
        e.submit_tx_unsigned(Transaction {
            from,
            to: Some(crate::precompile_abi::MERSENNET_ORDERS_PRECOMPILE),
            value: U256::ZERO,
            data: Bytes::from(data),
            gas_limit: 600_000,
            gas_price: U256::from(1u64),
            nonce,
            chain_id: Some(e.chain_id),
            signature: None,
            tx_type: 0,
            shielded_payload: None,
            hash: None,
            raw: None,
        })
        .expect("tx accepted");
        produce(e);
    }
    fn col(e: &Engine, a: Address) -> U256 {
        e.orders
            .state
            .accounts
            .get(&a)
            .map(|x| x.collateral)
            .unwrap_or(U256::ZERO)
    }
    fn liquidate_calldata(account: Address) -> Vec<u8> {
        let mut d = crate::precompile_abi::liquidate_selector().to_vec();
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(account.as_slice());
        d.extend_from_slice(&w);
        d
    }

    /// Alice runs 20 long @ 100 on 300 collateral (6.7x). The mark falls to
    /// 88: equity 60 < maintenance 88 → liquidatable. A keeper's `liquidate`
    /// sweeps her position into bob's bid at 90 (−200 → 100 collateral left),
    /// takes the 1% fee on 1,800 notional (18: 9 keeper, 9 fund), and the
    /// position is gone. Bob's side settles +200 (zero-sum). A healthy
    /// account cannot be liquidated (returns false, nothing changes), and an
    /// under-water account can still reduce its own position.
    #[test]
    fn keeper_liquidation_closes_on_the_book_and_pays_the_fee() {
        let mut e = engine();
        let alice = addr(9);
        let bob = addr(8);
        let keeper = addr(7);
        for a in [alice, bob, keeper] {
            e.fund_account(a, U256::from(5_000u64) * U256::from(MRSN), 0);
        }
        e.mersennet_orders_add_market("MRSN".to_string(), U256::from(1u64), U256::from(1u64));
        let m = MarketId(1);
        produce(&mut e); // block 1: settlement switch (nothing to migrate)
        assert_eq!(e.orders.state.maintenance_margin_bps, 500);

        call(
            &mut e,
            alice,
            0,
            crate::precompile_abi::encode_deposit_collateral(U256::from(300u64)),
        );
        call(
            &mut e,
            bob,
            0,
            crate::precompile_abi::encode_deposit_collateral(U256::from(3_000u64)),
        );
        // Bob sells 20 @ 100 to alice.
        call(
            &mut e,
            bob,
            1,
            crate::precompile_abi::encode_place_order(
                1,
                false,
                U256::from(100u64),
                U256::from(20u64),
                0,
            ),
        );
        call(
            &mut e,
            alice,
            1,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(100u64),
                U256::from(20u64),
                0,
            ),
        );
        assert_eq!(e.orders.state.accounts[&alice].positions[&m].size, 20);

        // Healthy: a keeper call returns false and changes nothing.
        call(&mut e, keeper, 0, liquidate_calldata(alice));
        assert_eq!(
            e.orders.state.accounts[&alice].positions[&m].size, 20,
            "healthy account untouched"
        );
        assert!(e.orders.state.liquidatable_accounts().is_empty());

        // Mark falls to 88 (bob and the keeper print 1 @ 88).
        call(
            &mut e,
            bob,
            2,
            crate::precompile_abi::encode_place_order(
                1,
                false,
                U256::from(88u64),
                U256::from(1u64),
                0,
            ),
        );
        call(
            &mut e,
            keeper,
            1,
            crate::precompile_abi::encode_deposit_collateral(U256::from(1_000u64)),
        );
        call(
            &mut e,
            keeper,
            2,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(88u64),
                U256::from(1u64),
                0,
            ),
        );
        assert_eq!(e.orders.state.markets[&m].last_price, U256::from(88u64));
        assert!(
            e.orders.state.is_liquidatable(alice),
            "equity 60 < maintenance 88"
        );
        assert_eq!(e.orders.state.liquidatable_accounts(), vec![alice]);

        // Under water, alice can still reduce: she sells 2 @ 88 into the keeper's bid.
        call(
            &mut e,
            keeper,
            3,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(88u64),
                U256::from(2u64),
                0,
            ),
        );
        call(
            &mut e,
            alice,
            2,
            crate::precompile_abi::encode_place_order(
                1,
                false,
                U256::from(88u64),
                U256::from(2u64),
                0,
            ),
        );
        assert_eq!(
            e.orders.state.accounts[&alice].positions[&m].size, 18,
            "reducing fill allowed under water"
        );
        assert_eq!(
            col(&e, alice),
            U256::from(276u64),
            "2 × (88 − 100) = −24 settled"
        );

        // Bob bids 18 @ 90; the keeper liquidates alice.
        call(
            &mut e,
            bob,
            3,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(90u64),
                U256::from(18u64),
                0,
            ),
        );
        let bob_before = col(&e, bob);
        let fund_before = e.orders.state.insurance_fund;
        let keeper_before = col(&e, keeper);
        call(&mut e, keeper, 4, liquidate_calldata(alice));
        assert_eq!(
            e.orders.state.accounts[&alice].positions[&m].size, 0,
            "position closed on the book"
        );
        // 18 × (90 − 100) = −180 → 96 left; fee 1% of 1,620 = 16 → 80 left.
        assert_eq!(col(&e, alice), U256::from(80u64), "loss settled, fee taken");
        assert_eq!(
            col(&e, keeper) - keeper_before,
            U256::from(8u64),
            "keeper earns half the fee"
        );
        assert_eq!(
            e.orders.state.insurance_fund - fund_before,
            U256::from(8u64),
            "fund earns half the fee"
        );
        // Bob is short 21 at a VWAP entry of 99 (20 @ 100 + 1 @ 88): closing 18 @ 90 earns 18 × 9 = 162.
        assert_eq!(
            col(&e, bob) - bob_before,
            U256::from(162u64),
            "bob's side settles the mirror image"
        );
        assert!(!e.orders.state.is_liquidatable(alice));
        assert!(e.orders.state.accounts[&alice].open_orders.is_empty());
        assert_eq!(e.orders.state.bad_debt, U256::ZERO);
    }

    /// When the loss exceeds the collateral, the insurance fund pays the
    /// shortfall and only what it cannot cover stays as bad debt.
    #[test]
    fn insurance_fund_absorbs_the_shortfall_first() {
        let mut e = engine();
        let alice = addr(9);
        let bob = addr(8);
        let keeper = addr(7);
        for a in [alice, bob, keeper] {
            e.fund_account(a, U256::from(5_000u64) * U256::from(MRSN), 0);
        }
        e.mersennet_orders_add_market("MRSN".to_string(), U256::from(1u64), U256::from(1u64));
        let m = MarketId(1);
        produce(&mut e);
        e.orders.state.insurance_fund = U256::from(50u64);
        call(
            &mut e,
            alice,
            0,
            crate::precompile_abi::encode_deposit_collateral(U256::from(200u64)),
        );
        call(
            &mut e,
            bob,
            0,
            crate::precompile_abi::encode_deposit_collateral(U256::from(3_000u64)),
        );
        call(
            &mut e,
            bob,
            1,
            crate::precompile_abi::encode_place_order(
                1,
                false,
                U256::from(100u64),
                U256::from(20u64),
                0,
            ),
        );
        call(
            &mut e,
            alice,
            1,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(100u64),
                U256::from(20u64),
                0,
            ),
        );
        // Gap down: only a bid at 85 is left → closing 20 loses 300 against 200 collateral.
        call(
            &mut e,
            bob,
            2,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(85u64),
                U256::from(20u64),
                0,
            ),
        );
        call(
            &mut e,
            keeper,
            0,
            crate::precompile_abi::encode_deposit_collateral(U256::from(100u64)),
        );
        call(
            &mut e,
            keeper,
            1,
            crate::precompile_abi::encode_place_order(
                1,
                false,
                U256::from(86u64),
                U256::from(1u64),
                0,
            ),
        );
        call(
            &mut e,
            bob,
            3,
            crate::precompile_abi::encode_place_order(
                1,
                true,
                U256::from(86u64),
                U256::from(1u64),
                0,
            ),
        ); // last price 86 → alice equity 200 − 280 < 0
        assert!(e.orders.state.is_liquidatable(alice));
        call(&mut e, keeper, 2, liquidate_calldata(alice));
        assert_eq!(e.orders.state.accounts[&alice].positions[&m].size, 0);
        assert_eq!(col(&e, alice), U256::ZERO, "collateral wiped");
        // Shortfall 100: the fund had 50 → 0; 50 remains as bad debt; no fee (nothing left).
        assert_eq!(e.orders.state.insurance_fund, U256::ZERO);
        assert_eq!(e.orders.state.bad_debt, U256::from(50u64));
        assert_eq!(
            col(&e, keeper),
            U256::from(100u64),
            "no fee when the account has nothing left"
        );
    }
}
