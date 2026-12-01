use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use once_cell::sync::Lazy;
use revm::db::InMemoryDB;
use revm::handler::register::EvmHandler;
use revm::interpreter::{Gas, InstructionResult};
use revm::precompile::Precompile;
use revm::primitives::{
    Address, B256, Bytes, Env, KECCAK_EMPTY, PrecompileError, PrecompileErrors, PrecompileOutput,
    PrecompileResult, U256, keccak256,
};
use revm::{
    ContextPrecompile, ContextStatefulPrecompileMut, FrameOrResult, FrameResult, InnerEvmContext,
};

use crate::code_publication::CodePublicationRegistry;
use crate::errors::MersennetOrdersError;
use crate::events::{DomainEvent, MersennetOrdersEvent};
use crate::mersennet_orders::{MarketId, MersennetOrdersState, OrderId, Side, TimeInForce};
use crate::precompile_abi::*;
use crate::shielded_evm::{ShieldedEnvelope, ShieldedEvm};
use crate::zk_proofs::StateTransitionProof;

// ---------------------------------------------------------------------------
// Call-frame identity for the stateful precompiles.
//
// revm hands a context precompile the transaction environment only, so the
// orders and staking precompiles historically authorised on `env.tx.caller`
// — the transaction ORIGIN. A contract calling the precompile therefore acted
// as whoever sent the transaction: contracts could not own CLOB accounts, and
// any contract a user interacted with could place orders (or, once agent
// delegation is live, grant an agent) on the user's account. From
// `frame_caller_height` the precompiles authorise on the immediate caller of
// the call frame (`msg.sender`) and check the frame's value, like a contract
// would. The frame is recorded by a wrapper around the EVM's `call` handler,
// which runs for the top-level call too (caller = origin there, so direct
// transactions behave exactly as before).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct FrameInfo {
    caller: Address,
    value: U256,
}

thread_local! {
    static CURRENT_FRAME: Cell<Option<FrameInfo>> = const { Cell::new(None) };
}

/// Consensus switch: 0 = origin semantics everywhere (legacy).
static FRAME_CALLER_HEIGHT: AtomicU64 = AtomicU64::new(0);

pub fn set_frame_caller_height(height: u64) {
    FRAME_CALLER_HEIGHT.store(height, Ordering::SeqCst);
}

pub fn frame_caller_height() -> u64 {
    FRAME_CALLER_HEIGHT.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// Business errors as reverts.
//
// revm turns a precompile `Err` into `InstructionResult::PrecompileError`: a
// halt with empty output that consumes the whole gas limit. For the CLOB and
// staking precompiles that meant a refused order ("insufficient collateral",
// "unknown market", "not the order's owner", …) burned 300k gas and told the
// caller nothing — neither a wallet nor `eth_call` could show a reason. From
// `revert_reasons_height` the wrapper around the EVM's `call` handler rewrites
// such an outcome into an ordinary revert: `Error(string)` output with the
// precompile's message, and only the call's base gas charged — the rest is
// returned to the caller exactly as a Solidity `require` would.
//
// The message travels through a thread-local because revm drops the error
// payload on its way to the frame result; the precompile stashes it right
// before returning `Err`, the wrapper takes it right after. Fatal errors
// (poisoned context) keep their fatal semantics.
// ---------------------------------------------------------------------------

/// Consensus switch: 0 = legacy halts (no reason, all gas burned).
static REVERT_REASONS_HEIGHT: AtomicU64 = AtomicU64::new(0);

pub fn set_revert_reasons_height(height: u64) {
    REVERT_REASONS_HEIGHT.store(height, Ordering::SeqCst);
}

pub fn revert_reasons_height() -> u64 {
    REVERT_REASONS_HEIGHT.load(Ordering::SeqCst)
}

pub fn revert_reasons_active(height: u64) -> bool {
    let switch = revert_reasons_height();
    switch > 0 && height >= switch
}

// ---------------------------------------------------------------------------
// Precompile state follows the EVM's call frames.
//
// The CLOB and staking precompiles keep their state (accounts, collateral,
// orders, positions, the staking registry) in `MersennetOrdersState`, outside
// the EVM journal, while the MRSN they move is journaled. From
// `precompile_rollback_height`, a call frame that ends in a revert or a halt
// also undoes every change the precompiles made inside it (and the events
// they recorded), exactly as the EVM undoes its own state: the first time a
// precompile is called inside a contract frame, the state is copied; the
// frame that fails puts the copy back; a frame that succeeds hands its copy
// to its parent, which keeps the earliest. A transaction that calls a
// precompile directly needs no copy: nothing runs after the precompile in it.
// ---------------------------------------------------------------------------

/// Consensus switch: 0 = off (precompile state outlives a reverted frame).
static PRECOMPILE_ROLLBACK_HEIGHT: AtomicU64 = AtomicU64::new(0);

pub fn set_precompile_rollback_height(height: u64) {
    PRECOMPILE_ROLLBACK_HEIGHT.store(height, Ordering::SeqCst);
}

pub fn precompile_rollback_height() -> u64 {
    PRECOMPILE_ROLLBACK_HEIGHT.load(Ordering::SeqCst)
}

fn precompile_rollback_active(height: u64) -> bool {
    let switch = precompile_rollback_height();
    switch > 0 && height >= switch
}

/// The precompile state before the first change inside a frame, with how
/// many events had been recorded by then.
struct OrdersCopy {
    state: MersennetOrdersState,
    events: usize,
}

thread_local! {
    /// One entry per open contract frame of the running transaction: the
    /// copy taken before the first precompile change inside it, if any.
    static FRAME_COPIES: std::cell::RefCell<Vec<Option<Box<OrdersCopy>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn copy_orders() -> Option<Box<OrdersCopy>> {
    let state = with_orders(|s| s.clone()).ok()?;
    let events = MERSENNET_ORDERS_EVENTS.lock().ok()?.len();
    Some(Box::new(OrdersCopy { state, events }))
}

fn restore_orders(copy: Box<OrdersCopy>) {
    let OrdersCopy { state, events } = *copy;
    let _ = with_orders(|s| *s = state);
    if let Ok(mut buffer) = MERSENNET_ORDERS_EVENTS.lock() {
        buffer.truncate(events);
    }
}

/// A precompile is about to run: inside a contract frame, copy the state
/// for the innermost frame unless it already holds an earlier copy.
fn copy_before_precompile() {
    FRAME_COPIES.with(|frames| {
        let mut frames = frames.borrow_mut();
        if let Some(top) = frames.last_mut()
            && top.is_none()
        {
            *top = copy_orders();
        }
    });
}

/// A contract frame ended: undo the precompile changes made inside it if it
/// failed, else hand its copy to the parent frame.
fn settle_frame(succeeded: bool) {
    FRAME_COPIES.with(|frames| {
        let mut frames = frames.borrow_mut();
        let Some(copy) = frames.pop() else {
            return;
        };
        match (succeeded, copy) {
            (false, Some(copy)) => restore_orders(copy),
            (true, Some(copy)) => {
                if let Some(parent) = frames.last_mut()
                    && parent.is_none()
                {
                    *parent = Some(copy);
                }
            }
            (_, None) => {}
        }
    });
}

/// Gas a reverted stateful-precompile call is charged from the switch: the
/// base cost of the cheapest mutating call. Deterministic and independent of
/// how far the call got before the check that refused it.
pub const GAS_PRECOMPILE_REVERT: u64 = GAS_CANCEL_ORDER;

thread_local! {
    static LAST_BUSINESS_ERROR_TEXT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Run a stateful precompile and remember the message of a business error so
/// the call wrapper can turn the halt into a reasoned revert.
fn with_business_error<F: FnOnce() -> PrecompileResult>(f: F) -> PrecompileResult {
    LAST_BUSINESS_ERROR_TEXT.with(|c| *c.borrow_mut() = None);
    let out = f();
    if let Err(PrecompileErrors::Error(e)) = &out {
        let msg = match e {
            PrecompileError::Other(m) => m.clone(),
            other => format!("{other:?}"),
        };
        LAST_BUSINESS_ERROR_TEXT.with(|c| *c.borrow_mut() = Some(msg));
    }
    out
}

fn take_business_error() -> Option<String> {
    LAST_BUSINESS_ERROR_TEXT.with(|c| c.borrow_mut().take())
}

/// ABI-encode `Error(string)` (selector 0x08c379a0) the way Solidity does.
pub fn encode_error_string(msg: &str) -> Bytes {
    let bytes = msg.as_bytes();
    let mut out = Vec::with_capacity(4 + 64 + bytes.len().div_ceil(32) * 32);
    out.extend_from_slice(&[0x08, 0xc3, 0x79, 0xa0]);
    out.extend_from_slice(&encode_u256(U256::from(32u64)));
    out.extend_from_slice(&encode_u256(U256::from(bytes.len() as u64)));
    out.extend_from_slice(bytes);
    out.resize(4 + 64 + bytes.len().div_ceil(32) * 32, 0);
    Bytes::from(out)
}

/// `(caller, value)` the stateful precompiles authorise on at `height`.
fn precompile_principal(evmctx: &InnerEvmContext<InMemoryDB>, height: u64) -> (Address, U256) {
    let switch = frame_caller_height();
    if switch > 0
        && height >= switch
        && let Some(f) = CURRENT_FRAME.with(|c| c.get())
    {
        return (f.caller, f.value);
    }
    (evmctx.env.tx.caller, evmctx.env.tx.value)
}

// ---------------------------------------------------------------------------
// Global MersennetOrders context — set before block execution, cleared after.
// ---------------------------------------------------------------------------

static MERSENNET_ORDERS_CTX: Lazy<Mutex<Option<Arc<Mutex<MersennetOrdersState>>>>> =
    Lazy::new(|| Mutex::new(None));

static TRANSPARENT_MERSENNET_ORDERS_ENABLED: AtomicBool = AtomicBool::new(true);

// Domain-event sink for CLOB mutations executed inside the precompile.
// The precompile has no access to the engine, so fills/cancels/deposits are
// buffered here and drained into `block.domain_events` after tx execution —
// on BOTH the produce and import paths (imports re-execute the same txs, so
// followers regenerate identical events deterministically). Recording is
// gated so read-only paths (eth_call / estimateGas, which run against a
// cloned state) never leak phantom events.
static MERSENNET_ORDERS_EVENTS: Lazy<Mutex<Vec<DomainEvent>>> =
    Lazy::new(|| Mutex::new(Vec::new()));
static MERSENNET_ORDERS_EVENTS_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_orders_event_recording(enabled: bool) {
    MERSENNET_ORDERS_EVENTS_ENABLED.store(enabled, Ordering::SeqCst);
    if !enabled {
        MERSENNET_ORDERS_EVENTS.lock().unwrap().clear();
    }
}

pub fn drain_orders_events() -> Vec<DomainEvent> {
    std::mem::take(&mut *MERSENNET_ORDERS_EVENTS.lock().unwrap())
}

fn record_orders_event(event: MersennetOrdersEvent) {
    if MERSENNET_ORDERS_EVENTS_ENABLED.load(Ordering::SeqCst) {
        MERSENNET_ORDERS_EVENTS
            .lock()
            .unwrap()
            .push(DomainEvent::MersennetOrders(event));
    }
}

pub fn set_mersennet_orders_context(state: Arc<Mutex<MersennetOrdersState>>) {
    *MERSENNET_ORDERS_CTX.lock().unwrap() = Some(state);
}

pub fn clear_mersennet_orders_context() {
    *MERSENNET_ORDERS_CTX.lock().unwrap() = None;
}

pub fn set_transparent_mersennet_orders_enabled(enabled: bool) {
    TRANSPARENT_MERSENNET_ORDERS_ENABLED.store(enabled, Ordering::SeqCst);
}

pub fn transparent_mersennet_orders_enabled() -> bool {
    TRANSPARENT_MERSENNET_ORDERS_ENABLED.load(Ordering::SeqCst)
}

fn with_orders<F, R>(f: F) -> Result<R, PrecompileErrors>
where
    F: FnOnce(&mut MersennetOrdersState) -> R,
{
    let guard = MERSENNET_ORDERS_CTX
        .lock()
        .map_err(|_| PrecompileErrors::Fatal {
            msg: "mersennet orders context lock poisoned".into(),
        })?;
    let arc = guard.as_ref().ok_or_else(|| PrecompileErrors::Fatal {
        msg: "mersennet orders context not set".into(),
    })?;
    let mut state = arc.lock().map_err(|_| PrecompileErrors::Fatal {
        msg: "mersennet orders state lock poisoned".into(),
    })?;
    Ok(f(&mut state))
}

// ---------------------------------------------------------------------------
// Handler register — plugs the precompile into an EVM builder.
// ---------------------------------------------------------------------------

/// Stateful wrapper so the orders precompile receives `&mut InnerEvmContext`
/// (journaled state + db) and can move native MRSN — depositCollateral debits
/// the caller into the escrow at this precompile's address; withdrawCollateral
/// pays it back. Collateral is therefore 1:1 backed by native MRSN.
#[derive(Clone)]
struct MersennetOrdersPrecompile;

impl ContextStatefulPrecompileMut<InMemoryDB> for MersennetOrdersPrecompile {
    fn call_mut(
        &mut self,
        bytes: &Bytes,
        gas_limit: u64,
        evmctx: &mut InnerEvmContext<InMemoryDB>,
    ) -> PrecompileResult {
        with_business_error(|| mersennet_orders_precompile(bytes, gas_limit, evmctx))
    }
}

/// Delegated staking precompile (0x…0400). Shares the orders shared-context
/// (the staking ledger lives inside `MersennetOrdersState`), and escrows
/// delegated principal + delegator rewards at its own address.
#[derive(Clone)]
struct StakingPrecompile;

impl ContextStatefulPrecompileMut<InMemoryDB> for StakingPrecompile {
    fn call_mut(
        &mut self,
        bytes: &Bytes,
        gas_limit: u64,
        evmctx: &mut InnerEvmContext<InMemoryDB>,
    ) -> PrecompileResult {
        with_business_error(|| staking_precompile(bytes, gas_limit, evmctx))
    }
}

#[allow(clippy::arc_with_non_send_sync)]
pub fn register_mersennet_orders_precompile(handler: &mut EvmHandler<'_, (), InMemoryDB>) {
    // Record the frame about to run so a precompile invoked by it knows its
    // immediate caller. Precompiles execute synchronously inside
    // `make_call_frame`, so set-before / clear-after is exact; a call that
    // opens a real frame instead clears it, and the next CALL sets it again.
    let prev_call = handler.execution.call.clone();
    handler.execution.call = Arc::new(move |ctx, inputs| {
        CURRENT_FRAME.with(|c| {
            c.set(Some(FrameInfo {
                caller: inputs.caller,
                value: inputs.value.get(),
            }))
        });
        let target = inputs.target_address;
        let gas_limit = inputs.gas_limit;
        let height = ctx.evm.env.block.number.saturating_to::<u64>();
        let rollback = precompile_rollback_active(height);
        if rollback {
            if ctx.evm.journaled_state.depth == 0 {
                // A new transaction: no frame of an earlier one is open.
                FRAME_COPIES.with(|frames| frames.borrow_mut().clear());
            }
            let stateful = [inputs.target_address, inputs.bytecode_address]
                .iter()
                .any(|a| *a == MERSENNET_ORDERS_PRECOMPILE || *a == STAKING_PRECOMPILE);
            if stateful {
                copy_before_precompile();
            }
        }
        let mut out = prev_call(ctx, inputs);
        CURRENT_FRAME.with(|c| c.set(None));
        if rollback && matches!(out, Ok(FrameOrResult::Frame(_))) {
            FRAME_COPIES.with(|frames| frames.borrow_mut().push(None));
        }
        // A refused CLOB/staking call becomes a reasoned revert from the switch.
        if (target == MERSENNET_ORDERS_PRECOMPILE || target == STAKING_PRECOMPILE)
            && revert_reasons_active(height)
            && let Ok(FrameOrResult::Result(FrameResult::Call(outcome))) = &mut out
            && outcome.result.result == InstructionResult::PrecompileError
            && let Some(msg) = take_business_error()
        {
            let mut gas = Gas::new(gas_limit);
            let _ = gas.record_cost(GAS_PRECOMPILE_REVERT.min(gas_limit)); // <= limit by construction
            outcome.result.result = InstructionResult::Revert;
            outcome.result.output = encode_error_string(&msg);
            outcome.result.gas = gas;
        } else {
            take_business_error();
        }
        out
    });
    let prev_call_return = handler.execution.call_return.clone();
    handler.execution.call_return = Arc::new(move |ctx, frame, result| {
        let height = ctx.evm.env.block.number.saturating_to::<u64>();
        if precompile_rollback_active(height) {
            settle_frame(result.result.is_ok());
        }
        prev_call_return(ctx, frame, result)
    });
    let prev_create = handler.execution.create.clone();
    handler.execution.create = Arc::new(move |ctx, inputs| {
        let height = ctx.evm.env.block.number.saturating_to::<u64>();
        let rollback = precompile_rollback_active(height);
        if rollback && ctx.evm.journaled_state.depth == 0 {
            FRAME_COPIES.with(|frames| frames.borrow_mut().clear());
        }
        let out = prev_create(ctx, inputs);
        if rollback && matches!(out, Ok(FrameOrResult::Frame(_))) {
            FRAME_COPIES.with(|frames| frames.borrow_mut().push(None));
        }
        out
    });
    let prev_create_return = handler.execution.create_return.clone();
    handler.execution.create_return = Arc::new(move |ctx, frame, result| {
        let height = ctx.evm.env.block.number.saturating_to::<u64>();
        if precompile_rollback_active(height) {
            settle_frame(result.result.is_ok());
        }
        prev_create_return(ctx, frame, result)
    });
    let prev_load = handler.pre_execution.load_precompiles.clone();
    handler.pre_execution.load_precompiles = Arc::new(move || {
        let mut precompiles = prev_load();
        precompiles.extend([
            (
                MERSENNET_ORDERS_PRECOMPILE,
                ContextPrecompile::ContextStatefulMut(Box::new(MersennetOrdersPrecompile)),
            ),
            (
                STAKING_PRECOMPILE,
                ContextPrecompile::ContextStatefulMut(Box::new(StakingPrecompile)),
            ),
        ]);
        precompiles
    });
}

// ---------------------------------------------------------------------------
// Shielded precompiles — Phase 4 of the privacy redesign.
//
// 0x0200 → shieldedTransfer(bytes) — bincode(ShieldedTransferTx)
// 0x0201 → shield(uint256,bytes) / unshield(bytes) bridge
// 0x0300 → verifyStateProof(bytes) — SP1 light-client gate
//
// All three share the global ShieldedEvm context. See ADR-014,
// ADR-017, ADR-018.
// ---------------------------------------------------------------------------

static SHIELDED_EVM_CTX: Lazy<Mutex<Option<Arc<Mutex<ShieldedEvm>>>>> =
    Lazy::new(|| Mutex::new(None));

pub fn set_shielded_evm_context(evm: Arc<Mutex<ShieldedEvm>>) {
    *SHIELDED_EVM_CTX.lock().unwrap() = Some(evm);
}

pub fn clear_shielded_evm_context() {
    *SHIELDED_EVM_CTX.lock().unwrap() = None;
}

#[derive(Debug)]
struct CodePublicationContext {
    registry: Arc<Mutex<CodePublicationRegistry>>,
    /// Pre-tx `address -> code_hash` snapshot. The publication precompile
    /// only ever reads code hashes, so snapshotting just those (instead of
    /// cloning the entire `InMemoryDB` per transaction) keeps identical
    /// semantics at a fraction of the cost.
    code_hashes: HashMap<Address, B256>,
    block_number: u64,
}

static CODE_PUBLICATION_CTX: Lazy<Mutex<Option<Arc<Mutex<CodePublicationContext>>>>> =
    Lazy::new(|| Mutex::new(None));

pub fn set_code_publication_context(
    registry: Arc<Mutex<CodePublicationRegistry>>,
    code_hashes: HashMap<Address, B256>,
    block_number: u64,
) {
    *CODE_PUBLICATION_CTX.lock().unwrap() = Some(Arc::new(Mutex::new(CodePublicationContext {
        registry,
        code_hashes,
        block_number,
    })));
}

pub fn clear_code_publication_context() {
    *CODE_PUBLICATION_CTX.lock().unwrap() = None;
}

fn with_code_publication<F, R>(f: F) -> Result<R, PrecompileErrors>
where
    F: FnOnce(&mut CodePublicationContext) -> Result<R, PrecompileErrors>,
{
    let guard = CODE_PUBLICATION_CTX
        .lock()
        .map_err(|_| PrecompileErrors::Fatal {
            msg: "code publication context lock poisoned".into(),
        })?;
    let arc = guard.as_ref().ok_or_else(|| PrecompileErrors::Fatal {
        msg: "code publication context not set".into(),
    })?;
    let mut state = arc.lock().map_err(|_| PrecompileErrors::Fatal {
        msg: "code publication state lock poisoned".into(),
    })?;
    f(&mut state)
}

fn with_shielded_evm<F, R>(f: F) -> Result<R, PrecompileErrors>
where
    F: FnOnce(&mut ShieldedEvm) -> R,
{
    let guard = SHIELDED_EVM_CTX
        .lock()
        .map_err(|_| PrecompileErrors::Fatal {
            msg: "shielded evm context lock poisoned".into(),
        })?;
    let arc = guard.as_ref().ok_or_else(|| PrecompileErrors::Fatal {
        msg: "shielded evm context not set (call set_shielded_evm_context first)".into(),
    })?;
    let mut state = arc.lock().map_err(|_| PrecompileErrors::Fatal {
        msg: "shielded evm state lock poisoned".into(),
    })?;
    Ok(f(&mut state))
}

#[allow(clippy::arc_with_non_send_sync)]
pub fn register_shielded_precompiles(handler: &mut EvmHandler<'_, (), InMemoryDB>) {
    let prev_load = handler.pre_execution.load_precompiles.clone();
    handler.pre_execution.load_precompiles = Arc::new(move || {
        let mut precompiles = prev_load();
        precompiles.extend([
            (
                SHIELDED_TRANSFER_PRECOMPILE,
                ContextPrecompile::Ordinary(Precompile::Env(shielded_transfer_precompile)),
            ),
            (
                SHIELD_BRIDGE_PRECOMPILE,
                ContextPrecompile::Ordinary(Precompile::Env(shield_bridge_precompile)),
            ),
            (
                STATE_PROOF_VERIFIER_PRECOMPILE,
                ContextPrecompile::Ordinary(Precompile::Env(state_proof_verifier_precompile)),
            ),
        ]);
        precompiles
    });
}

#[allow(clippy::arc_with_non_send_sync)]
pub fn register_code_publication_precompile(handler: &mut EvmHandler<'_, (), InMemoryDB>) {
    let prev_load = handler.pre_execution.load_precompiles.clone();
    handler.pre_execution.load_precompiles = Arc::new(move || {
        let mut precompiles = prev_load();
        precompiles.extend([(
            CODE_PUBLICATION_PRECOMPILE,
            ContextPrecompile::Ordinary(Precompile::Env(code_publication_precompile)),
        )]);
        precompiles
    });
}

// ---------------------------------------------------------------------------
// 0x0200 — shieldedTransfer(bytes)
// Input: 4-byte selector || ABI-encoded bytes(payload)
//        payload = bincode(ShieldedEnvelope::Transfer(ShieldedTransferTx))
// Output: 32-byte bool (success).
// ---------------------------------------------------------------------------

fn shielded_transfer_precompile(input: &Bytes, gas_limit: u64, _env: &Env) -> PrecompileResult {
    check_gas(gas_limit, GAS_SHIELDED_TRANSFER)?;
    let payload = abi_decode_bytes(input)?;
    let envelope: ShieldedEnvelope = bincode::deserialize(&payload)
        .map_err(|e| PrecompileError::other(format!("shieldedTransfer: invalid bincode: {e}")))?;

    let success = match envelope {
        ShieldedEnvelope::Transfer(t) => {
            with_shielded_evm(|evm| evm.apply_shielded_transfer(&t))?.is_ok()
        }
        _ => return Err(PrecompileError::other("shieldedTransfer: wrong envelope variant").into()),
    };

    Ok(PrecompileOutput::new(
        GAS_SHIELDED_TRANSFER,
        Bytes::from(encode_bool(success).to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// 0x0201 — shield(uint256 amount, bytes payload) / unshield(bytes payload)
// Dispatches on the 4-byte selector.
// ---------------------------------------------------------------------------

fn shield_bridge_precompile(input: &Bytes, gas_limit: u64, _env: &Env) -> PrecompileResult {
    if input.len() < 4 {
        return Err(PrecompileError::other("shield_bridge: input too short").into());
    }
    let sel = [input[0], input[1], input[2], input[3]];

    if sel == shield_selector() {
        check_gas(gas_limit, GAS_SHIELD)?;
        // shield(uint256,bytes) — amount lives in word 0, the
        // bytes-offset in word 1, then the bytes blob. We only
        // consume the bytes blob; the amount must match the inner
        // ShieldTx (the inner amount is the source of truth, so we
        // reject any mismatch).
        let amount_word =
            read_word(input, 0).ok_or_else(|| PrecompileError::other("shield: missing amount"))?;
        let amount = decode_u256(amount_word);
        let payload = abi_decode_bytes_at(input, 1)?;
        let envelope: ShieldedEnvelope = bincode::deserialize(&payload)
            .map_err(|e| PrecompileError::other(format!("shield: invalid bincode: {e}")))?;
        let tx = match envelope {
            ShieldedEnvelope::Shield(t) => t,
            _ => return Err(PrecompileError::other("shield: wrong envelope variant").into()),
        };
        if tx.amount != amount {
            return Err(PrecompileError::other("shield: amount mismatch with envelope").into());
        }
        let ok = with_shielded_evm(|evm| evm.apply_shield(&tx))?.is_ok();
        return Ok(PrecompileOutput::new(
            GAS_SHIELD,
            Bytes::from(encode_bool(ok).to_vec()),
        ));
    }

    if sel == unshield_selector() {
        check_gas(gas_limit, GAS_UNSHIELD)?;
        let payload = abi_decode_bytes(input)?;
        let envelope: ShieldedEnvelope = bincode::deserialize(&payload)
            .map_err(|e| PrecompileError::other(format!("unshield: invalid bincode: {e}")))?;
        let tx = match envelope {
            ShieldedEnvelope::Unshield(t) => t,
            _ => return Err(PrecompileError::other("unshield: wrong envelope variant").into()),
        };
        let ok = with_shielded_evm(|evm| evm.apply_unshield(&tx))?.is_ok();
        return Ok(PrecompileOutput::new(
            GAS_UNSHIELD,
            Bytes::from(encode_bool(ok).to_vec()),
        ));
    }

    Err(PrecompileError::other("shield_bridge: unknown selector").into())
}

// ---------------------------------------------------------------------------
// 0x0300 — verifyStateProof(bytes proof_bincode) → (bool)
// Light-client / bridge gate. Verifies a StateTransitionProof
// produced by `state_proof::prove_block`.
// ---------------------------------------------------------------------------

fn state_proof_verifier_precompile(input: &Bytes, gas_limit: u64, _env: &Env) -> PrecompileResult {
    check_gas(gas_limit, GAS_STATE_PROOF_VERIFY)?;
    let payload = abi_decode_bytes(input)?;
    let proof: StateTransitionProof = bincode::deserialize(&payload)
        .map_err(|e| PrecompileError::other(format!("verifyStateProof: invalid bincode: {e}")))?;
    let ok = crate::state_proof::verify_block_proof(&proof);
    Ok(PrecompileOutput::new(
        GAS_STATE_PROOF_VERIFY,
        Bytes::from(encode_bool(ok).to_vec()),
    ))
}

fn code_publication_precompile(input: &Bytes, gas_limit: u64, env: &Env) -> PrecompileResult {
    if input.len() < 4 {
        return Err(PrecompileError::other("code publication: input too short").into());
    }

    let sel = [input[0], input[1], input[2], input[3]];
    let caller = env.tx.caller;

    if sel == publish_code_hash_selector() {
        check_gas(gas_limit, GAS_CODE_PUBLICATION_UPDATE)?;
        let contract_word = read_word(input, 0)
            .ok_or_else(|| PrecompileError::other("publishCodeHash: missing contract"))?;
        let contract = decode_address(contract_word);
        let metadata = abi_decode_bytes_at(input, 1)?;
        let metadata_uri =
            if metadata.is_empty() {
                None
            } else {
                Some(String::from_utf8(metadata).map_err(|_| {
                    PrecompileError::other("publishCodeHash: invalid UTF-8 metadata")
                })?)
            };

        with_code_publication(|ctx| {
            let code_hash = ctx
                .code_hashes
                .get(&contract)
                .copied()
                .unwrap_or(KECCAK_EMPTY);
            ctx.registry
                .lock()
                .map_err(|_| PrecompileErrors::Fatal {
                    msg: "code publication registry mutex poisoned".into(),
                })?
                .publish(caller, contract, code_hash, metadata_uri, ctx.block_number)
                .map_err(|e| PrecompileError::other(e.to_string()).into())
        })?;

        return Ok(PrecompileOutput::new(
            GAS_CODE_PUBLICATION_UPDATE,
            Bytes::from(encode_bool(true).to_vec()),
        ));
    }

    if sel == revoke_code_hash_selector() {
        check_gas(gas_limit, GAS_CODE_PUBLICATION_UPDATE)?;
        let contract_word = read_word(input, 0)
            .ok_or_else(|| PrecompileError::other("revokeCodeHash: missing contract"))?;
        let contract = decode_address(contract_word);

        with_code_publication(|ctx| {
            ctx.registry
                .lock()
                .map_err(|_| PrecompileErrors::Fatal {
                    msg: "code publication registry mutex poisoned".into(),
                })?
                .revoke(caller, contract)
                .map_err(|e| PrecompileError::other(e.to_string()).into())
        })?;

        return Ok(PrecompileOutput::new(
            GAS_CODE_PUBLICATION_UPDATE,
            Bytes::from(encode_bool(true).to_vec()),
        ));
    }

    Err(PrecompileError::other("code publication: unknown selector").into())
}

/// Decode `bytes` argument that lives in slot 0 (head = offset @ 0,
/// then length || data). For minimal-shape calls we treat the input
/// as just `selector || raw_payload` and skip the 4-byte selector.
fn abi_decode_bytes(input: &Bytes) -> Result<Vec<u8>, PrecompileErrors> {
    if input.len() < 4 {
        return Err(PrecompileError::other("abi_decode_bytes: input < 4").into());
    }
    abi_decode_bytes_at(input, 0)
}

/// Decode `bytes` at parameter slot `slot` (0-indexed after the
/// 4-byte selector).
fn abi_decode_bytes_at(input: &Bytes, slot: usize) -> Result<Vec<u8>, PrecompileErrors> {
    if input.len() < 4 {
        return Err(PrecompileError::other("abi: input < 4").into());
    }
    let head_word =
        read_word(input, slot).ok_or_else(|| PrecompileError::other("abi: missing head word"))?;
    // Offset is relative to the start of the parameter area
    // (i.e. byte 4 of the input).
    let offset_u = U256::from_be_bytes(head_word);
    let offset: usize = offset_u
        .try_into()
        .map_err(|_| PrecompileError::other("abi: offset too large"))?;
    let start = 4usize
        .checked_add(offset)
        .ok_or_else(|| PrecompileError::other("abi: bad offset"))?;
    if input.len() < start + 32 {
        return Err(PrecompileError::other("abi: truncated len word").into());
    }
    let mut len_bytes = [0u8; 32];
    len_bytes.copy_from_slice(&input[start..start + 32]);
    let len: usize = U256::from_be_bytes(len_bytes)
        .try_into()
        .map_err(|_| PrecompileError::other("abi: length too large"))?;
    let data_start = start + 32;
    if input.len() < data_start + len {
        return Err(PrecompileError::other("abi: truncated data").into());
    }
    Ok(input[data_start..data_start + len].to_vec())
}

// ---------------------------------------------------------------------------
// Main precompile entry-point (dispatches on function selector).
// ---------------------------------------------------------------------------

fn mersennet_orders_precompile(
    input: &Bytes,
    gas_limit: u64,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    if !transparent_mersennet_orders_enabled() {
        return Err(PrecompileError::other(
            "transparent MersennetOrders precompile disabled after privacy activation",
        )
        .into());
    }

    if input.len() < 4 {
        return Err(PrecompileError::other("input too short for function selector").into());
    }

    let height = evmctx.env.block.number.saturating_to::<u64>();
    let (caller, call_value) = precompile_principal(evmctx, height);

    // Non-payable: the deposit amount is taken from calldata and debited
    // explicitly, so any attached value would be escrowed without crediting
    // anyone. Reject it (the frame revert returns the value to the caller).
    if call_value != U256::ZERO {
        return Err(PrecompileError::other(
            "MersennetOrders precompile is non-payable; send value 0 (the deposit amount is in calldata)",
        )
        .into());
    }

    let sel = [input[0], input[1], input[2], input[3]];

    // Agent delegation: a transaction signed by an agent key trades as the
    // account that granted it. Only trading calls resolve through the grant;
    // collateral moves, grants and market listing stay with the real signer.
    let trader = with_orders(|state| state.effective_owner(caller, height))?;

    if sel == place_order_selector() {
        handle_place_order(input, gas_limit, trader)
    } else if sel == place_order_ext_selector() {
        handle_place_order_ext(input, gas_limit, trader)
    } else if sel == create_market_selector() {
        handle_create_market(input, gas_limit, caller, evmctx)
    } else if sel == cancel_order_selector() {
        handle_cancel_order(input, gas_limit, trader)
    } else if sel == set_agent_selector() {
        handle_set_agent(input, gas_limit, caller, height)
    } else if sel == revoke_agent_selector() {
        handle_revoke_agent(input, gas_limit, caller)
    } else if sel == agent_of_selector() {
        handle_agent_of(input, gas_limit)
    } else if sel == deposit_collateral_selector() {
        handle_deposit_collateral(input, gas_limit, caller, evmctx)
    } else if sel == contribute_insurance_selector() {
        handle_contribute_insurance(input, gas_limit, caller, evmctx)
    } else if sel == withdraw_collateral_selector() {
        handle_withdraw_collateral(input, gas_limit, caller, evmctx)
    } else if sel == deposit_collateral_multi_selector() {
        handle_deposit_collateral_multi(input, gas_limit, caller, evmctx)
    } else if sel == withdraw_collateral_multi_selector() {
        handle_withdraw_collateral_multi(input, gas_limit, caller, evmctx)
    } else if sel == get_collateral_multi_selector() {
        handle_get_collateral_multi(input, gas_limit)
    } else if sel == get_position_selector() {
        handle_get_position(input, gas_limit, trader)
    } else if sel == get_collateral_selector() {
        handle_get_collateral(input, gas_limit, trader)
    } else if sel == is_liquidatable_selector() {
        handle_is_liquidatable(input, gas_limit)
    } else if sel == liquidate_selector() {
        handle_liquidate(input, gas_limit, caller)
    } else if sel == get_best_bid_ask_selector() {
        handle_get_best_bid_ask(input, gas_limit)
    } else {
        Err(PrecompileError::other("unknown function selector").into())
    }
}

// ---------------------------------------------------------------------------
// Gas guard
// ---------------------------------------------------------------------------

fn check_gas(gas_limit: u64, required: u64) -> Result<(), PrecompileErrors> {
    if gas_limit < required {
        Err(PrecompileError::OutOfGas.into())
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// placeOrder(uint64 marketId, bool isBuy, uint256 price, uint256 size, uint8 tif)
//   -> (uint256 orderId, uint256 filled, uint256 remaining)
// ---------------------------------------------------------------------------

fn handle_place_order(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_PLACE_ORDER)?;

    let market_id_w =
        read_word(input, 0).ok_or_else(|| PrecompileError::other("missing marketId"))?;
    let is_buy_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing isBuy"))?;
    let price_w = read_word(input, 2).ok_or_else(|| PrecompileError::other("missing price"))?;
    let size_w = read_word(input, 3).ok_or_else(|| PrecompileError::other("missing size"))?;
    let tif_w = read_word(input, 4).ok_or_else(|| PrecompileError::other("missing tif"))?;

    let market_id = MarketId(decode_u64(market_id_w));
    let side = if decode_bool(is_buy_w) {
        Side::Buy
    } else {
        Side::Sell
    };
    let price = decode_u256(price_w);
    let size = decode_u256(size_w);
    let tif = match decode_u8(tif_w) {
        0 => TimeInForce::Gtc,
        1 => TimeInForce::Ioc,
        2 => TimeInForce::Fok,
        _ => return Err(PrecompileError::other("invalid TimeInForce value").into()),
    };

    let outcome =
        with_orders(|state| state.submit_order(caller, market_id, side, price, size, tif))?;

    let outcome = outcome.map_err(|e| PrecompileError::other(e.to_string()))?;

    record_orders_event(MersennetOrdersEvent::OrderSubmitted {
        order_id: outcome.order_id,
        owner: caller,
        market_id,
        side,
        price,
        size,
        tif,
        filled: outcome.filled,
        remaining: outcome.remaining,
    });
    for trade in &outcome.trades {
        record_orders_event(MersennetOrdersEvent::Trade {
            taker: trade.taker,
            maker: trade.maker,
            market_id: trade.market,
            side: trade.side,
            price: trade.price,
            size: trade.size,
        });
    }
    // Resting orders of the same account that the taker would have hit are
    // cancelled by self-trade prevention; tell indexers like any cancel.
    for cancelled_id in with_orders(|state| std::mem::take(&mut state.self_trade_cancels))? {
        record_orders_event(MersennetOrdersEvent::OrderCancelled {
            order_id: cancelled_id,
            owner: caller,
            market_id,
        });
    }

    let order_id_val = outcome
        .order_id
        .map(|id| U256::from(id.0))
        .unwrap_or(U256::ZERO);

    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&encode_u256(order_id_val));
    out.extend_from_slice(&encode_u256(outcome.filled));
    out.extend_from_slice(&encode_u256(outcome.remaining));

    Ok(PrecompileOutput::new(GAS_PLACE_ORDER, Bytes::from(out)))
}

// ---------------------------------------------------------------------------
// placeOrderExt(uint64 marketId, bool isBuy, uint256 price, uint256 size,
//               uint8 tif, uint8 flags, uint64 expireAtBlock)
//   -> (uint256 orderId, uint256 filled, uint256 remaining)
// flags bit 0 = post-only. expireAtBlock 0 = never (plain GTC).
// ---------------------------------------------------------------------------

fn handle_place_order_ext(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_PLACE_ORDER)?;

    let market_id_w =
        read_word(input, 0).ok_or_else(|| PrecompileError::other("missing marketId"))?;
    let is_buy_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing isBuy"))?;
    let price_w = read_word(input, 2).ok_or_else(|| PrecompileError::other("missing price"))?;
    let size_w = read_word(input, 3).ok_or_else(|| PrecompileError::other("missing size"))?;
    let tif_w = read_word(input, 4).ok_or_else(|| PrecompileError::other("missing tif"))?;
    let flags_w = read_word(input, 5).ok_or_else(|| PrecompileError::other("missing flags"))?;
    let expire_w =
        read_word(input, 6).ok_or_else(|| PrecompileError::other("missing expireAtBlock"))?;

    let market_id = MarketId(decode_u64(market_id_w));
    let side = if decode_bool(is_buy_w) {
        Side::Buy
    } else {
        Side::Sell
    };
    let price = decode_u256(price_w);
    let size = decode_u256(size_w);
    let tif = match decode_u8(tif_w) {
        0 => TimeInForce::Gtc,
        1 => TimeInForce::Ioc,
        2 => TimeInForce::Fok,
        _ => return Err(PrecompileError::other("invalid TimeInForce value").into()),
    };
    let flags = decode_u8(flags_w);
    if flags & !0x01 != 0 {
        return Err(PrecompileError::other("unknown order flags").into());
    }
    let post_only = flags & 0x01 != 0;
    let expire_at = decode_u64(expire_w);

    let outcome = with_orders(|state| {
        state.submit_order_ext(
            caller, market_id, side, price, size, tif, post_only, expire_at,
        )
    })?;
    let outcome = outcome.map_err(|e| PrecompileError::other(e.to_string()))?;

    record_orders_event(MersennetOrdersEvent::OrderSubmitted {
        order_id: outcome.order_id,
        owner: caller,
        market_id,
        side,
        price,
        size,
        tif,
        filled: outcome.filled,
        remaining: outcome.remaining,
    });
    for trade in &outcome.trades {
        record_orders_event(MersennetOrdersEvent::Trade {
            taker: trade.taker,
            maker: trade.maker,
            market_id: trade.market,
            side: trade.side,
            price: trade.price,
            size: trade.size,
        });
    }
    // Resting orders of the same account that the taker would have hit are
    // cancelled by self-trade prevention; tell indexers like any cancel.
    for cancelled_id in with_orders(|state| std::mem::take(&mut state.self_trade_cancels))? {
        record_orders_event(MersennetOrdersEvent::OrderCancelled {
            order_id: cancelled_id,
            owner: caller,
            market_id,
        });
    }

    let order_id_val = outcome
        .order_id
        .map(|id| U256::from(id.0))
        .unwrap_or(U256::ZERO);

    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&encode_u256(order_id_val));
    out.extend_from_slice(&encode_u256(outcome.filled));
    out.extend_from_slice(&encode_u256(outcome.remaining));

    Ok(PrecompileOutput::new(GAS_PLACE_ORDER, Bytes::from(out)))
}

// ---------------------------------------------------------------------------
// createMarket(bytes32 symbol, uint256 tickSize, uint256 lotSize)
//   -> (uint64 marketId)
// Permissionless listing. Charges CREATE_MARKET_FEE_WEI native MRSN from the
// caller into the precompile escrow and credits the CLOB insurance fund.
// ---------------------------------------------------------------------------

fn handle_create_market(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_CREATE_MARKET)?;

    let symbol_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing symbol"))?;
    let tick_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing tickSize"))?;
    let lot_w = read_word(input, 2).ok_or_else(|| PrecompileError::other("missing lotSize"))?;

    let symbol_len = symbol_w.iter().position(|b| *b == 0).unwrap_or(32);
    let symbol = std::str::from_utf8(&symbol_w[..symbol_len])
        .map_err(|_| PrecompileError::other("symbol must be ASCII"))?
        .to_string();
    let tick_size = decode_u256(tick_w);
    let lot_size = decode_u256(lot_w);

    // Listing fee: escrow first (journaled — a frame revert undoes it),
    // create the market only if payment succeeded.
    let fee = U256::from(CREATE_MARKET_FEE_WEI);
    match evmctx
        .journaled_state
        .transfer(&caller, &MERSENNET_ORDERS_PRECOMPILE, fee, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("createMarket: state error"))?
    {
        None => {}
        Some(_) => {
            return Err(PrecompileError::other(
                "insufficient MRSN balance for the market listing fee",
            )
            .into());
        }
    }

    // The fund counts collateral units: from the mark switch the fee is
    // credited as such (100 MRSN is 100 units, not 10^20).
    let height = evmctx.env.block.number.saturating_to::<u64>();
    let created = with_orders(|state| {
        let credit = if state.contributions_active(height) {
            fee.checked_div(state.wei_per_unit(height)).unwrap_or(fee)
        } else {
            fee
        };
        state
            .create_market_checked(symbol.clone(), tick_size, lot_size)
            .inspect(|_| {
                state.insurance_fund = state.insurance_fund.saturating_add(credit);
            })
    })?;
    let market_id = match created {
        Ok(id) => id,
        Err(e) => {
            // Refund the escrowed fee before surfacing the error — the frame
            // may not revert if a wrapping contract swallows the failure.
            let _ = evmctx.journaled_state.transfer(
                &MERSENNET_ORDERS_PRECOMPILE,
                &caller,
                fee,
                &mut evmctx.db,
            );
            return Err(PrecompileError::other(e.to_string()).into());
        }
    };

    record_orders_event(MersennetOrdersEvent::MarketAdded {
        market_id,
        symbol,
        tick_size,
        lot_size,
    });

    let mut out = [0u8; 32];
    out[24..32].copy_from_slice(&market_id.0.to_be_bytes());
    Ok(PrecompileOutput::new(
        GAS_CREATE_MARKET,
        Bytes::from(out.to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// cancelOrder(uint256 orderId) -> (bool success)
// ---------------------------------------------------------------------------

fn handle_cancel_order(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_CANCEL_ORDER)?;

    let id_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing orderId"))?;
    let order_id = OrderId(decode_u256(id_w).as_limbs()[0]);

    // Ownership is enforced here: a caller can only cancel its own resting
    // orders. Cancelling by iterating IDs across other accounts (order-book
    // griefing / manipulation) is rejected with "caller does not own".
    let cancelled = with_orders(|state| state.cancel_order_owned(order_id, caller))?
        .map_err(|e| PrecompileError::other(e.to_string()))?;
    let success = cancelled.is_some();
    if let Some(order) = cancelled {
        record_orders_event(MersennetOrdersEvent::OrderCancelled {
            order_id: order.id,
            owner: order.owner,
            market_id: order.market,
        });
    }

    Ok(PrecompileOutput::new(
        GAS_CANCEL_ORDER,
        Bytes::from(encode_bool(success).to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// setAgent(address agent, uint64 expiresAtBlock) -> (bool)
// revokeAgent(address agent) -> (bool revoked)
// agentOf(address agent) -> (address owner, uint64 expiresAtBlock)
// ---------------------------------------------------------------------------

fn handle_set_agent(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    height: u64,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_SET_AGENT)?;
    let agent_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing agent"))?;
    let exp_w =
        read_word(input, 1).ok_or_else(|| PrecompileError::other("missing expiresAtBlock"))?;
    let agent = decode_address(agent_w);
    let expires = decode_u64(exp_w);
    with_orders(|state| state.set_agent(caller, agent, expires, height))?
        .map_err(|e| PrecompileError::other(e.to_string()))?;
    record_orders_event(MersennetOrdersEvent::AgentSet {
        owner: caller,
        agent,
        expires_at_block: expires,
    });
    Ok(PrecompileOutput::new(
        GAS_SET_AGENT,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

fn handle_revoke_agent(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_SET_AGENT)?;
    let agent_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing agent"))?;
    let agent = decode_address(agent_w);
    let revoked = with_orders(|state| state.revoke_agent(caller, agent))?
        .map_err(|e| PrecompileError::other(e.to_string()))?;
    if revoked {
        record_orders_event(MersennetOrdersEvent::AgentRevoked {
            owner: caller,
            agent,
        });
    }
    Ok(PrecompileOutput::new(
        GAS_SET_AGENT,
        Bytes::from(encode_bool(revoked).to_vec()),
    ))
}

fn handle_agent_of(input: &Bytes, gas_limit: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_AGENT_OF)?;
    let agent_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing agent"))?;
    let agent = decode_address(agent_w);
    let grant = with_orders(|state| state.agents.get(&agent).copied())?;
    let (owner, exp) = grant
        .map(|g| (g.owner, g.expires_at_block))
        .unwrap_or((Address::ZERO, 0));
    let mut out = Vec::with_capacity(64);
    let mut w = [0u8; 32];
    w[12..].copy_from_slice(owner.as_slice());
    out.extend_from_slice(&w);
    out.extend_from_slice(&encode_u256(U256::from(exp)));
    Ok(PrecompileOutput::new(GAS_AGENT_OF, Bytes::from(out)))
}

// ---------------------------------------------------------------------------
// depositCollateral(uint256 amount) -> (bool success)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// contributeInsurance(uint256 amount) -> (bool)
// From the mark switch. Escrows `amount` collateral units of the caller's MRSN;
// they pay down bad debt first, the rest joins the insurance fund.
// ---------------------------------------------------------------------------

fn handle_contribute_insurance(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    let height = evmctx.env.block.number.saturating_to::<u64>();
    if !with_orders(|state| state.contributions_active(height))? {
        return Err(PrecompileError::other("unknown function selector").into());
    }
    check_gas(gas_limit, GAS_DEPOSIT_COLLATERAL)?;
    let amt_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let amount = decode_u256(amt_w);
    if amount.is_zero() {
        return Err(PrecompileError::other("contributeInsurance: amount must be positive").into());
    }
    let wei_per_unit = with_orders(|state| state.wei_per_unit(height))?;
    let wei = amount
        .checked_mul(wei_per_unit)
        .ok_or_else(|| PrecompileError::other("contribution amount too large"))?;
    // Escrow first (journaled — a frame revert undoes it), credit after.
    match evmctx
        .journaled_state
        .transfer(&caller, &MERSENNET_ORDERS_PRECOMPILE, wei, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("contributeInsurance: state error"))?
    {
        None => {}
        Some(_) => {
            return Err(
                PrecompileError::other("insufficient MRSN balance for the contribution").into(),
            );
        }
    }
    with_orders(|state| state.contribute_insurance(amount))?;
    Ok(PrecompileOutput::new(
        GAS_DEPOSIT_COLLATERAL,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

fn handle_deposit_collateral(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_DEPOSIT_COLLATERAL)?;

    let amt_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let amount = decode_u256(amt_w);
    // One collateral unit = 1 MRSN from the settlement switch (1 wei before).
    let height = evmctx.env.block.number.saturating_to::<u64>();
    let wei_per_unit = with_orders(|state| state.wei_per_unit(height))?;
    let wei = amount
        .checked_mul(wei_per_unit)
        .ok_or_else(|| PrecompileError::other("collateral amount too large"))?;

    // Escrow the native MRSN from the caller into this precompile's address
    // FIRST (journaled — a frame revert undoes it). Only on success do we credit
    // the orders-side collateral, so the two ledgers never desync.
    match evmctx
        .journaled_state
        .transfer(&caller, &MERSENNET_ORDERS_PRECOMPILE, wei, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("collateral deposit: state error"))?
    {
        None => {}
        Some(_) => {
            return Err(
                PrecompileError::other("insufficient MRSN balance for collateral deposit").into(),
            );
        }
    }

    with_orders(|state| state.deposit_collateral(caller, amount))?;
    record_orders_event(MersennetOrdersEvent::CollateralDeposited {
        owner: caller,
        amount,
    });

    Ok(PrecompileOutput::new(
        GAS_DEPOSIT_COLLATERAL,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// withdrawCollateral(uint256 amount) -> (bool success)
// ---------------------------------------------------------------------------

fn handle_withdraw_collateral(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_WITHDRAW_COLLATERAL)?;

    let amt_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let amount = decode_u256(amt_w);
    // One collateral unit = 1 MRSN from the settlement switch (1 wei before).
    let height = evmctx.env.block.number.saturating_to::<u64>();
    let wei_per_unit = with_orders(|state| state.wei_per_unit(height))?;
    let wei = amount
        .checked_mul(wei_per_unit)
        .ok_or_else(|| PrecompileError::other("collateral amount too large"))?;

    // Validate + decrement orders-side collateral first; it only succeeds if the
    // account stays above maintenance margin, and leaves collateral untouched on
    // failure. Return false (not an error) for an ineligible withdrawal.
    let withdraw_result = with_orders(|state| state.withdraw_collateral(caller, amount))?;
    if withdraw_result.is_err() {
        return Ok(PrecompileOutput::new(
            GAS_WITHDRAW_COLLATERAL,
            Bytes::from(encode_bool(false).to_vec()),
        ));
    }

    // Pay the native MRSN back out of the escrow. Under the deposit invariant the
    // escrow always covers it; if it somehow doesn't, roll the orders-side
    // decrement back so the two ledgers stay consistent.
    match evmctx
        .journaled_state
        .transfer(&MERSENNET_ORDERS_PRECOMPILE, &caller, wei, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("collateral withdrawal: state error"))?
    {
        None => Ok(PrecompileOutput::new(
            GAS_WITHDRAW_COLLATERAL,
            Bytes::from(encode_bool(true).to_vec()),
        )),
        Some(_) => {
            let _ = with_orders(|state| state.deposit_collateral(caller, amount));
            Err(PrecompileError::other("collateral withdrawal: escrow underfunded").into())
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-asset collateral: move ERC-20 balances into/out of the precompile
// escrow by writing the token's `balanceOf` mapping slots directly (no EVM
// sub-call). Storage key for `mapping(address=>uint256)` at slot `s` is
// keccak256(pad32(holder) ++ pad32(s)).
// ---------------------------------------------------------------------------

fn erc20_balance_slot(holder: Address, mapping_slot: U256) -> U256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(holder.as_slice());
    buf[32..64].copy_from_slice(&mapping_slot.to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(buf).0)
}

fn erc20_move(
    evmctx: &mut InnerEvmContext<InMemoryDB>,
    token: Address,
    mapping_slot: U256,
    from: Address,
    to: Address,
    amount: U256,
) -> Result<bool, PrecompileErrors> {
    // Warm the token account so sload/sstore can assume presence, and mark it
    // touched: revm's journal finalize drops untouched accounts at commit, so
    // without this the sstores below would be silently discarded.
    evmctx
        .journaled_state
        .load_account(token, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("erc20: token account load failed"))?;
    evmctx.journaled_state.touch(&token);

    let from_key = erc20_balance_slot(from, mapping_slot);
    let (from_bal, _) = evmctx
        .journaled_state
        .sload(token, from_key, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("erc20: sload failed"))?;
    if from_bal < amount {
        return Ok(false);
    }
    let to_key = erc20_balance_slot(to, mapping_slot);
    let (to_bal, _) = evmctx
        .journaled_state
        .sload(token, to_key, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("erc20: sload failed"))?;

    evmctx
        .journaled_state
        .sstore(token, from_key, from_bal - amount, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("erc20: sstore failed"))?;
    evmctx
        .journaled_state
        .sstore(token, to_key, to_bal.saturating_add(amount), &mut evmctx.db)
        .map_err(|_| PrecompileError::other("erc20: sstore failed"))?;
    Ok(true)
}

/// depositTokenCollateral(address token, uint256 amount) -> (bool)
fn handle_deposit_collateral_multi(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_DEPOSIT_COLLATERAL_MULTI)?;
    let token_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing token"))?;
    let amt_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let token = decode_address(token_w);
    let amount = decode_u256(amt_w);

    let asset = with_orders(|state| state.collateral_assets.get(&token).copied())?;
    let Some(asset) = asset else {
        return Err(PrecompileError::other("token is not a registered collateral asset").into());
    };
    if asset.weight_bps == 0 {
        return Err(PrecompileError::other("token is no longer accepted as collateral").into());
    }
    let mapping_slot = asset.balances_slot;

    let moved = erc20_move(
        evmctx,
        token,
        mapping_slot,
        caller,
        MERSENNET_ORDERS_PRECOMPILE,
        amount,
    )?;
    if !moved {
        return Err(PrecompileError::other("insufficient token balance for deposit").into());
    }

    with_orders(|state| state.deposit_token_collateral(caller, token, amount))?
        .map_err(|e| PrecompileError::other(e.message()))?;

    Ok(PrecompileOutput::new(
        GAS_DEPOSIT_COLLATERAL_MULTI,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// withdrawTokenCollateral(address token, uint256 amount) -> (bool)
fn handle_withdraw_collateral_multi(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_WITHDRAW_COLLATERAL_MULTI)?;
    let token_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing token"))?;
    let amt_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let token = decode_address(token_w);
    let amount = decode_u256(amt_w);

    // Decrement the CLOB-side balance first (enforces maintenance margin);
    // only then release the escrowed tokens.
    let slot = with_orders(|state| {
        let slot = state.collateral_assets.get(&token).map(|a| a.balances_slot);
        match slot {
            Some(s) => state
                .withdraw_token_collateral(caller, token, amount)
                .map(|_| s),
            None => Err(MersennetOrdersError::UnknownCollateralAsset),
        }
    })?;
    let mapping_slot = match slot {
        Ok(s) => s,
        Err(e) => {
            return Ok(PrecompileOutput::new(
                GAS_WITHDRAW_COLLATERAL_MULTI,
                Bytes::from({
                    let _ = e;
                    encode_bool(false).to_vec()
                }),
            ));
        }
    };

    let moved = erc20_move(
        evmctx,
        token,
        mapping_slot,
        MERSENNET_ORDERS_PRECOMPILE,
        caller,
        amount,
    )?;
    if !moved {
        // Roll the CLOB-side decrement back so ledgers stay consistent.
        let _ = with_orders(|state| state.deposit_token_collateral(caller, token, amount));
        return Err(PrecompileError::other("withdraw: escrow underfunded").into());
    }

    Ok(PrecompileOutput::new(
        GAS_WITHDRAW_COLLATERAL_MULTI,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// getTokenCollateral(address account, address token) -> (uint256 amount)
fn handle_get_collateral_multi(input: &Bytes, gas_limit: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_GET_COLLATERAL_MULTI)?;
    let acct_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing account"))?;
    let token_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing token"))?;
    let account = decode_address(acct_w);
    let token = decode_address(token_w);

    let amount = with_orders(|state| {
        state
            .accounts
            .get(&account)
            .and_then(|a| a.token_collateral.get(&token))
            .copied()
            .unwrap_or(U256::ZERO)
    })?;

    Ok(PrecompileOutput::new(
        GAS_GET_COLLATERAL_MULTI,
        Bytes::from(encode_u256(amount).to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// getPosition(uint64 marketId) -> (int128 size, uint256 entryPrice)
// ---------------------------------------------------------------------------

fn handle_get_position(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_GET_POSITION)?;

    let mid_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing marketId"))?;
    let market_id = MarketId(decode_u64(mid_w));

    let (size, entry_price) = with_orders(|state| {
        state
            .accounts
            .get(&caller)
            .and_then(|a| a.positions.get(&market_id))
            .map(|p| (p.size, p.entry_price))
            .unwrap_or((0, U256::ZERO))
    })?;

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&encode_i128(size));
    out.extend_from_slice(&encode_u256(entry_price));

    Ok(PrecompileOutput::new(GAS_GET_POSITION, Bytes::from(out)))
}

// ---------------------------------------------------------------------------
// getCollateral() -> (uint256 collateral)
// ---------------------------------------------------------------------------

fn handle_get_collateral(_input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_GET_COLLATERAL)?;

    let collateral = with_orders(|state| {
        state
            .accounts
            .get(&caller)
            .map(|a| a.collateral)
            .unwrap_or(U256::ZERO)
    })?;

    Ok(PrecompileOutput::new(
        GAS_GET_COLLATERAL,
        Bytes::from(encode_u256(collateral).to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// isLiquidatable(address account) -> (bool)
// ---------------------------------------------------------------------------

/// `liquidate(address account) -> bool`. Anyone may call; the keeper that
/// does earns half of the liquidation fee into its own collateral. Returns
/// false (no revert) when the account is not below maintenance margin.
fn handle_liquidate(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_LIQUIDATE)?;
    let acct_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing account"))?;
    let account = decode_address(acct_w);
    let outcome = with_orders(|state| state.liquidate_on_book(account, caller))?;
    let Ok(outcome) = outcome else {
        return Ok(PrecompileOutput::new(
            GAS_LIQUIDATE,
            Bytes::from(encode_bool(false).to_vec()),
        ));
    };
    for (order_id, market_id) in &outcome.cancelled_orders {
        record_orders_event(MersennetOrdersEvent::OrderCancelled {
            order_id: *order_id,
            owner: account,
            market_id: *market_id,
        });
    }
    for trade in &outcome.trades {
        record_orders_event(MersennetOrdersEvent::Trade {
            taker: trade.taker,
            maker: trade.maker,
            market_id: trade.market,
            side: trade.side,
            price: trade.price,
            size: trade.size,
        });
    }
    record_orders_event(MersennetOrdersEvent::Liquidation {
        owner: account,
        liquidated: outcome.fully_closed,
    });
    Ok(PrecompileOutput::new(
        GAS_LIQUIDATE,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

fn handle_is_liquidatable(input: &Bytes, gas_limit: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_IS_LIQUIDATABLE)?;

    let addr_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing account"))?;
    let account = decode_address(addr_w);

    let liquidatable = with_orders(|state| state.is_liquidatable(account))?;

    Ok(PrecompileOutput::new(
        GAS_IS_LIQUIDATABLE,
        Bytes::from(encode_bool(liquidatable).to_vec()),
    ))
}

// ---------------------------------------------------------------------------
// getBestBidAsk(uint64 marketId) -> (uint256 bestBid, uint256 bestAsk)
// ---------------------------------------------------------------------------

fn handle_get_best_bid_ask(input: &Bytes, gas_limit: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_GET_BEST_BID_ASK)?;

    let mid_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing marketId"))?;
    let market_id = MarketId(decode_u64(mid_w));

    let (best_bid, best_ask) = with_orders(|state| match state.order_book(market_id) {
        Some(view) => {
            let bid = view.bids.last().map(|l| l.price).unwrap_or(U256::ZERO);
            let ask = view.asks.first().map(|l| l.price).unwrap_or(U256::ZERO);
            (bid, ask)
        }
        None => (U256::ZERO, U256::ZERO),
    })?;

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&encode_u256(best_bid));
    out.extend_from_slice(&encode_u256(best_ask));

    Ok(PrecompileOutput::new(
        GAS_GET_BEST_BID_ASK,
        Bytes::from(out),
    ))
}

// ═══════════════════════════════════════════════════════════════════════════
// Delegated staking precompile (0x…0400)
// ═══════════════════════════════════════════════════════════════════════════

fn staking_precompile(
    input: &Bytes,
    gas_limit: u64,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    if input.len() < 4 {
        return Err(PrecompileError::other("input too short for function selector").into());
    }
    let current_block = evmctx.env.block.number.saturating_to::<u64>();
    let (caller, call_value) = precompile_principal(evmctx, current_block);
    if call_value != U256::ZERO {
        return Err(PrecompileError::other(
            "staking precompile is non-payable; the amount is in calldata",
        )
        .into());
    }
    let sel = [input[0], input[1], input[2], input[3]];

    if sel == delegate_selector() {
        handle_delegate(input, gas_limit, caller, evmctx)
    } else if sel == undelegate_selector() {
        handle_undelegate(input, gas_limit, caller, current_block)
    } else if sel == claim_rewards_selector() {
        handle_claim_rewards(input, gas_limit, caller, evmctx)
    } else if sel == withdraw_unbonded_selector() {
        handle_withdraw_unbonded(gas_limit, caller, current_block, evmctx)
    } else if sel == get_delegation_selector() {
        handle_get_delegation(input, gas_limit)
    } else if sel == get_validator_staking_selector() {
        handle_get_validator_staking(input, gas_limit)
    } else if sel == get_unbonding_selector() {
        handle_get_unbonding(input, gas_limit, current_block)
    } else if sel == register_validator_selector() {
        handle_register_validator(input, gas_limit, caller, current_block, evmctx)
    } else if sel == add_self_stake_selector() {
        handle_add_self_stake(input, gas_limit, caller, evmctx)
    } else if sel == unregister_validator_selector() {
        handle_unregister_validator(input, gas_limit, caller)
    } else if sel == rotate_validator_key_selector() {
        handle_rotate_validator_key(input, gas_limit, caller)
    } else {
        Err(PrecompileError::other("unknown function selector").into())
    }
}

// ─── Open validator set ─────────────────────────────────────────────────────

fn verify_registration_proof(
    operator: Address,
    identity: Address,
    proof: &[u8],
) -> Result<(), PrecompileErrors> {
    let msg = crate::crypto::validator_registration_message(operator, identity);
    let signer = crate::crypto::recover_eip191(msg.as_bytes(), proof)
        .map_err(|e| PrecompileError::other(format!("invalid identity proof: {e}")))?;
    if signer != identity {
        return Err(PrecompileError::other("identity proof was not signed by the node key").into());
    }
    Ok(())
}

/// registerValidator(address identity, uint256 selfStake, uint256 commissionBps, bytes proof)
/// The caller becomes the operator; `selfStake` MRSN is escrowed from its
/// balance; `proof` is the node key's signature over the registration message
/// (the node prints it via `whoami` / `mersennet_nodeIdentity`).
fn handle_register_validator(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    current_block: u64,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_REGISTER_VALIDATOR)?;
    let identity = decode_address(
        read_word(input, 0).ok_or_else(|| PrecompileError::other("missing identity"))?,
    );
    let amount = decode_u256(
        read_word(input, 1).ok_or_else(|| PrecompileError::other("missing selfStake"))?,
    );
    let commission = decode_u256(
        read_word(input, 2).ok_or_else(|| PrecompileError::other("missing commissionBps"))?,
    );
    let proof = read_bytes_arg(input, 3).ok_or_else(|| PrecompileError::other("missing proof"))?;
    let commission_bps: u64 = commission.try_into().unwrap_or(u64::MAX);
    if commission_bps > 10_000 {
        return Err(PrecompileError::other("commissionBps must be <= 10000").into());
    }
    verify_registration_proof(caller, identity, &proof)?;

    // Escrow the self-stake (journaled — a frame revert undoes it).
    match evmctx
        .journaled_state
        .transfer(&caller, &STAKING_PRECOMPILE, amount, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("registerValidator: state error"))?
    {
        None => {}
        Some(_) => {
            return Err(
                PrecompileError::other("insufficient MRSN balance for the self-stake").into(),
            );
        }
    }
    let result = with_orders(|state| {
        state
            .staking
            .register_validator(caller, identity, amount, commission_bps, current_block)
    })?;
    if let Err(e) = result {
        let _ =
            evmctx
                .journaled_state
                .transfer(&STAKING_PRECOMPILE, &caller, amount, &mut evmctx.db);
        return Err(PrecompileError::other(e.message()).into());
    }
    Ok(PrecompileOutput::new(
        GAS_REGISTER_VALIDATOR,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// addSelfStake(address identity, uint256 amount)
fn handle_add_self_stake(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_VALIDATOR_ADMIN)?;
    let identity = decode_address(
        read_word(input, 0).ok_or_else(|| PrecompileError::other("missing identity"))?,
    );
    let amount =
        decode_u256(read_word(input, 1).ok_or_else(|| PrecompileError::other("missing amount"))?);
    match evmctx
        .journaled_state
        .transfer(&caller, &STAKING_PRECOMPILE, amount, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("addSelfStake: state error"))?
    {
        None => {}
        Some(_) => return Err(PrecompileError::other("insufficient MRSN balance").into()),
    }
    let result = with_orders(|state| state.staking.add_self_stake(caller, identity, amount))?;
    if let Err(e) = result {
        let _ =
            evmctx
                .journaled_state
                .transfer(&STAKING_PRECOMPILE, &caller, amount, &mut evmctx.db);
        return Err(PrecompileError::other(e.message()).into());
    }
    Ok(PrecompileOutput::new(
        GAS_VALIDATOR_ADMIN,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// unregisterValidator(address identity) — leaves at the next epoch; the
/// self-stake then unbonds and is collected with withdrawUnbonded().
fn handle_unregister_validator(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_VALIDATOR_ADMIN)?;
    let identity = decode_address(
        read_word(input, 0).ok_or_else(|| PrecompileError::other("missing identity"))?,
    );
    let result = with_orders(|state| state.staking.unregister_validator(caller, identity))?;
    result.map_err(|e| PrecompileError::other(e.message()))?;
    Ok(PrecompileOutput::new(
        GAS_VALIDATOR_ADMIN,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// rotateValidatorKey(address identity, address newIdentity, bytes proof) —
/// proof is signed by the NEW node key; takes effect at the next epoch.
fn handle_rotate_validator_key(input: &Bytes, gas_limit: u64, caller: Address) -> PrecompileResult {
    check_gas(gas_limit, GAS_VALIDATOR_ADMIN)?;
    let identity = decode_address(
        read_word(input, 0).ok_or_else(|| PrecompileError::other("missing identity"))?,
    );
    let new_identity = decode_address(
        read_word(input, 1).ok_or_else(|| PrecompileError::other("missing newIdentity"))?,
    );
    let proof = read_bytes_arg(input, 2).ok_or_else(|| PrecompileError::other("missing proof"))?;
    verify_registration_proof(caller, new_identity, &proof)?;
    let result = with_orders(|state| {
        state
            .staking
            .rotate_identity(caller, identity, new_identity)
    })?;
    result.map_err(|e| PrecompileError::other(e.message()))?;
    Ok(PrecompileOutput::new(
        GAS_VALIDATOR_ADMIN,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// delegate(address validator, uint256 amount)
fn handle_delegate(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_DELEGATE)?;
    let val_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing validator"))?;
    let amt_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let validator = decode_address(val_w);
    let amount = decode_u256(amt_w);

    // Escrow the principal first (journaled — a frame revert undoes it).
    match evmctx
        .journaled_state
        .transfer(&caller, &STAKING_PRECOMPILE, amount, &mut evmctx.db)
        .map_err(|_| PrecompileError::other("delegate: state error"))?
    {
        None => {}
        Some(_) => {
            return Err(PrecompileError::other("insufficient MRSN balance to delegate").into());
        }
    }

    let result = with_orders(|state| state.staking.delegate(caller, validator, amount))?;
    if let Err(e) = result {
        // Refund the escrow before surfacing the error.
        let _ =
            evmctx
                .journaled_state
                .transfer(&STAKING_PRECOMPILE, &caller, amount, &mut evmctx.db);
        return Err(PrecompileError::other(e.message()).into());
    }

    Ok(PrecompileOutput::new(
        GAS_DELEGATE,
        Bytes::from(encode_bool(true).to_vec()),
    ))
}

/// undelegate(address validator, uint256 amount) -> (uint256 unlockAtBlock)
fn handle_undelegate(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    current_block: u64,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_UNDELEGATE)?;
    let val_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing validator"))?;
    let amt_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing amount"))?;
    let validator = decode_address(val_w);
    let amount = decode_u256(amt_w);

    let result = with_orders(|state| {
        state
            .staking
            .undelegate(caller, validator, amount, current_block)
    })?;
    let unlock_at = result.map_err(|e| PrecompileError::other(e.message()))?;

    Ok(PrecompileOutput::new(
        GAS_UNDELEGATE,
        Bytes::from(encode_u256(U256::from(unlock_at)).to_vec()),
    ))
}

/// claimRewards(address validator) -> (uint256 paid)
fn handle_claim_rewards(
    input: &Bytes,
    gas_limit: u64,
    caller: Address,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_CLAIM_REWARDS)?;
    let val_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing validator"))?;
    let validator = decode_address(val_w);

    let payout = with_orders(|state| state.staking.claim_rewards(caller, validator))?;
    if !payout.is_zero() {
        match evmctx
            .journaled_state
            .transfer(&STAKING_PRECOMPILE, &caller, payout, &mut evmctx.db)
            .map_err(|_| PrecompileError::other("claimRewards: state error"))?
        {
            None => {}
            Some(_) => {
                // Escrow underfunded — roll the accrual back and fail loudly.
                let _ = with_orders(|state| {
                    if let Some(d) = state.staking.delegations.get_mut(&(caller, validator)) {
                        d.pending_rewards = d.pending_rewards.saturating_add(payout);
                    }
                });
                return Err(
                    PrecompileError::other("claimRewards: staking escrow underfunded").into(),
                );
            }
        }
    }

    Ok(PrecompileOutput::new(
        GAS_CLAIM_REWARDS,
        Bytes::from(encode_u256(payout).to_vec()),
    ))
}

/// withdrawUnbonded() -> (uint256 paid)
fn handle_withdraw_unbonded(
    gas_limit: u64,
    caller: Address,
    current_block: u64,
    evmctx: &mut InnerEvmContext<InMemoryDB>,
) -> PrecompileResult {
    check_gas(gas_limit, GAS_WITHDRAW_UNBONDED)?;

    let payout = with_orders(|state| state.staking.withdraw_unbonded(caller, current_block))?;
    if !payout.is_zero() {
        match evmctx
            .journaled_state
            .transfer(&STAKING_PRECOMPILE, &caller, payout, &mut evmctx.db)
            .map_err(|_| PrecompileError::other("withdrawUnbonded: state error"))?
        {
            None => {}
            Some(_) => {
                return Err(
                    PrecompileError::other("withdrawUnbonded: staking escrow underfunded").into(),
                );
            }
        }
    }

    Ok(PrecompileOutput::new(
        GAS_WITHDRAW_UNBONDED,
        Bytes::from(encode_u256(payout).to_vec()),
    ))
}

/// getDelegation(address delegator, address validator)
///   -> (uint256 amount, uint256 pendingRewards)
fn handle_get_delegation(input: &Bytes, gas_limit: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_STAKING_VIEW)?;
    let del_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing delegator"))?;
    let val_w = read_word(input, 1).ok_or_else(|| PrecompileError::other("missing validator"))?;
    let delegator = decode_address(del_w);
    let validator = decode_address(val_w);

    let (amount, pending) = with_orders(|state| {
        let amount = state
            .staking
            .delegations
            .get(&(delegator, validator))
            .map(|d| d.amount)
            .unwrap_or(U256::ZERO);
        let pending = state.staking.pending_rewards(delegator, validator);
        (amount, pending)
    })?;

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&encode_u256(amount));
    out.extend_from_slice(&encode_u256(pending));
    Ok(PrecompileOutput::new(GAS_STAKING_VIEW, Bytes::from(out)))
}

/// getValidatorStaking(address validator)
///   -> (uint256 delegatedTotal, uint256 commissionBps)
fn handle_get_validator_staking(input: &Bytes, gas_limit: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_STAKING_VIEW)?;
    let val_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing validator"))?;
    let validator = decode_address(val_w);

    let (total, commission) = with_orders(|state| {
        state
            .staking
            .pools
            .get(&validator)
            .map(|p| (p.delegated_total, p.commission_bps))
            .unwrap_or((U256::ZERO, 0))
    })?;

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&encode_u256(total));
    out.extend_from_slice(&encode_u256(U256::from(commission)));
    Ok(PrecompileOutput::new(GAS_STAKING_VIEW, Bytes::from(out)))
}

/// getUnbonding(address delegator)
///   -> (uint256 totalUnbonding, uint256 withdrawableNow, uint256 nextUnlockBlock)
fn handle_get_unbonding(input: &Bytes, gas_limit: u64, current_block: u64) -> PrecompileResult {
    check_gas(gas_limit, GAS_STAKING_VIEW)?;
    let del_w = read_word(input, 0).ok_or_else(|| PrecompileError::other("missing delegator"))?;
    let delegator = decode_address(del_w);

    let (total, withdrawable, next_unlock) = with_orders(|state| {
        let mut total = U256::ZERO;
        let mut withdrawable = U256::ZERO;
        let mut next_unlock = 0u64;
        if let Some(entries) = state.staking.unbondings.get(&delegator) {
            for e in entries {
                total = total.saturating_add(e.amount);
                if e.unlock_at <= current_block {
                    withdrawable = withdrawable.saturating_add(e.amount);
                } else if next_unlock == 0 || e.unlock_at < next_unlock {
                    next_unlock = e.unlock_at;
                }
            }
        }
        (total, withdrawable, next_unlock)
    })?;

    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&encode_u256(total));
    out.extend_from_slice(&encode_u256(withdrawable));
    out.extend_from_slice(&encode_u256(U256::from(next_unlock)));
    Ok(PrecompileOutput::new(GAS_STAKING_VIEW, Bytes::from(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_mersennet_orders_precompile_rejects_when_disabled() {
        set_transparent_mersennet_orders_enabled(false);

        let input = Bytes::from(get_collateral_selector().to_vec());
        let mut evmctx = InnerEvmContext::new_with_env(InMemoryDB::default(), Box::default());
        let err = mersennet_orders_precompile(&input, GAS_GET_COLLATERAL, &mut evmctx)
            .expect_err("transparent precompile should be disabled");

        assert!(
            format!("{err:?}").contains("disabled after privacy activation"),
            "unexpected error: {err:?}"
        );

        set_transparent_mersennet_orders_enabled(true);
    }
}
