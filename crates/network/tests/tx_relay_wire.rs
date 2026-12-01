//! Regression tests for the transaction-relay wire format.
//!
//! A relayed transaction must survive the `Transaction -> WireTx -> JSON ->
//! WireTx -> Transaction` round-trip with its signature intact. Otherwise a
//! receiving validator sees an unsigned tx, rejects it, and externally
//! submitted transactions (faucet claims, trades) never get mined — the bug
//! that left faucet claims "successful" but balances empty on the live fleet.

use mersennet::crypto::{SignedTransaction, generate_keypair, recover_signer, sign_transaction};
use mersennet::engine::Transaction;
use mersennet_network::p2p::{WireTx, tx_to_wire, wire_to_tx};
use revm::primitives::{Bytes, U256};

fn sample_signed_tx() -> Transaction {
    let (key, from) = generate_keypair();
    let (_to_key, to) = generate_keypair();
    let tx = Transaction {
        from,
        to: Some(to),
        value: U256::from(1_000u64) * U256::from(10u64).pow(U256::from(18)),
        data: Bytes::new(),
        gas_limit: 21_000,
        gas_price: U256::from(1u64),
        nonce: 0,
        chain_id: Some(131_071),
        signature: None,
        tx_type: 0,
        shielded_payload: None,
        hash: None,
        raw: None,
    };
    // `sign_transaction` returns a SignedTransaction whose inner `tx`
    // carries the populated `signature` field.
    sign_transaction(&tx, &key).tx
}

#[test]
fn wire_roundtrip_preserves_signature() {
    let tx = sample_signed_tx();
    assert!(tx.signature.is_some(), "fixture must be signed");

    let wire = tx_to_wire(&tx);
    let bytes = serde_json::to_vec(&wire).expect("serialize WireTx");
    let decoded: WireTx = serde_json::from_slice(&bytes).expect("deserialize WireTx");
    let relayed = wire_to_tx(&decoded).expect("reconstruct tx");

    assert_eq!(
        relayed.signature, tx.signature,
        "signature must survive the gossip round-trip"
    );
    assert_eq!(relayed.from, tx.from);
    assert_eq!(relayed.nonce, tx.nonce);
    assert_eq!(relayed.value, tx.value);
    assert_eq!(relayed.chain_id, tx.chain_id);
}

#[test]
fn relayed_tx_recovers_original_signer() {
    let tx = sample_signed_tx();
    let expected = tx.from;

    let wire = tx_to_wire(&tx);
    let bytes = serde_json::to_vec(&wire).unwrap();
    let decoded: WireTx = serde_json::from_slice(&bytes).unwrap();
    let relayed = wire_to_tx(&decoded).unwrap();

    let (r, s, v) = relayed.signature.expect("relayed tx must be signed");
    let signed = SignedTransaction {
        tx: relayed.clone(),
        v: U256::from(v),
        r,
        s,
        tx_type: 0,
    };
    let recovered = recover_signer(&signed).expect("signature must verify");
    assert_eq!(
        recovered, expected,
        "validator must recover the original signer from a relayed tx"
    );
}

#[test]
fn block_wire_roundtrip_preserves_rewards() {
    use mersennet::consensus::Reward;
    use mersennet::engine::Engine;
    use mersennet_network::p2p::{WireBlock, block_to_wire, wire_to_block};
    use revm::primitives::Address;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let mut engine = Engine::new_with_state(131_071, dir.path());
    let (_k, alice) = generate_keypair();
    engine.fund_account(alice, U256::from(5_000_000u64), 0);
    let (_k2, bob) = generate_keypair();
    engine
        .transfer(
            alice,
            bob,
            U256::from(1_000u64),
            21_000,
            U256::from(1u64),
            0,
        )
        .unwrap();
    let mut block = engine.execute_block().unwrap();
    // Inject a reward so we can assert it survives the round-trip even
    // if the test engine produced none on its own.
    block.rewards.push(Reward {
        address: Address::from_slice(&[0x99; 20]),
        amount: U256::from(7u64),
    });

    let wire = block_to_wire(&block);
    let bytes = serde_json::to_vec(&wire).unwrap();
    let decoded: WireBlock = serde_json::from_slice(&bytes).unwrap();
    let relayed = wire_to_block(&decoded).expect("reconstruct block");

    assert_eq!(relayed.rewards.len(), block.rewards.len());
    let injected = relayed
        .rewards
        .iter()
        .find(|r| r.address == Address::from_slice(&[0x99; 20]))
        .expect("injected reward must survive round-trip");
    assert_eq!(injected.amount, U256::from(7u64));
    assert_eq!(relayed.transactions.len(), block.transactions.len());
    assert_eq!(relayed.state_root, block.state_root);
}

#[test]
fn legacy_wire_without_signature_is_unsigned() {
    // A WireTx serialized by an older node carries no signature fields.
    // It must still deserialize (serde defaults) and yield an unsigned tx
    // rather than failing to parse.
    let legacy = r#"{
        "from":"0000000000000000000000000000000000000001",
        "to":null,
        "value":"0",
        "data":"",
        "gas_limit":21000,
        "gas_price":"1",
        "nonce":0,
        "chain_id":131071
    }"#;
    let wire: WireTx = serde_json::from_str(legacy).expect("legacy WireTx must deserialize");
    let tx = wire_to_tx(&wire).expect("reconstruct legacy tx");
    assert!(tx.signature.is_none());
    assert_eq!(tx.tx_type, 0);
}

/// A wallet transaction can only be verified from the envelope it was signed
/// in, so the envelope has to survive the wire on its own and inside a block.
#[test]
fn wallet_envelope_survives_the_wire() {
    // EIP-1559 transfer on chain 131071 (mersennet::crypto::rlp_decode tests).
    let raw = hex::decode("02f86d8301ffff80010782520894ff00000000000000000000000000000000000011880de0b6b3a764000080c080a0622575814887e044fea9579b9cfd6884ace1d4f2e10e2e9fab58a4df0a3c0e03a060d1356f86b663b4887ed464262d3f84548036147f4d71e8c772806bb7058fae").unwrap();
    let tx = mersennet::crypto::decode_raw_signed_tx(&raw).unwrap().tx;
    assert_eq!(tx.raw.as_ref().map(|b| &b[..]), Some(&raw[..]));

    let json = serde_json::to_vec(&tx_to_wire(&tx)).unwrap();
    let back = wire_to_tx(&serde_json::from_slice::<WireTx>(&json).unwrap()).unwrap();
    assert_eq!(back.raw.as_ref().map(|b| &b[..]), Some(&raw[..]));
}

/// Blocks stored before transactions carried envelopes still load.
#[test]
fn stored_transaction_without_envelope_still_loads() {
    let mut stored = serde_json::to_value(sample_signed_tx()).unwrap();
    stored.as_object_mut().unwrap().remove("raw");
    let tx: Transaction = serde_json::from_value(stored).unwrap();
    assert!(tx.raw.is_none());
    assert!(
        !serde_json::to_string(&tx).unwrap().contains("\"raw\""),
        "an absent envelope is not written"
    );
}

/// An order placed from a wallet (legacy EIP-155 and EIP-1559, chain 19937,
/// throwaway key) relays in one datagram small enough to cross paths that
/// drop IP fragments, and the receiver rebuilds the same transaction from it.
/// The full wire form (parsed fields and envelope) was about 1.8 KB, above
/// the 1,472 bytes of one Ethernet datagram, so such paths lost every order.
#[test]
fn an_order_relays_in_one_unfragmented_datagram() {
    const LEGACY_ORDER: &str = "f9010b0784773594008307a12094000000000000000000000000000000000000010080b8a44c570d7300000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006400000000000000000000000000000000000000000000000000000000000003e80000000000000000000000000000000000000000000000000000000000000000829be5a04ad840fe3ba5232a887d8bee655edf0a60abb78a8eba28c40d00074c77948972a034db1a60fa574982dd1594a456667dcf39e54100545f3e2a1e9f078dbff09966";
    const EIP1559_ORDER: &str = "02f90112824de107843b9aca0084b2d05e008307a12094000000000000000000000000000000000000010080b8a44c570d7300000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006400000000000000000000000000000000000000000000000000000000000003e80000000000000000000000000000000000000000000000000000000000000000c001a0ee8533415f84b7e94beee9378063927dbb0770890484597fbfa2e5a244c93cb7a007d7ceb74790f73c1517bcd75afdb59db7128d6e100192038ca5032c9d33acab";
    mersennet_network::net_transport::set_compact_wire(true);
    for (what, raw_hex) in [("legacy", LEGACY_ORDER), ("EIP-1559", EIP1559_ORDER)] {
        let raw = hex::decode(raw_hex).unwrap();
        let signed = mersennet::crypto::decode_raw_signed_tx(&raw).unwrap();
        let wire = mersennet_network::p2p::tx_to_relay_wire(&signed.tx, Some(&raw));
        let packet = mersennet_network::net_transport::GossipPacket {
            topic: "tx".to_string(),
            data: serde_json::to_vec(&wire).unwrap(),
            id: "f".repeat(16),
            ttl: 3,
        };
        let datagram = serde_json::to_vec(&packet).unwrap();
        assert!(
            datagram.len() <= mersennet_network::p2p::NetworkNode::SAFE_DATAGRAM_BYTES,
            "{what} order: {} bytes in one datagram",
            datagram.len()
        );
        let back: mersennet_network::net_transport::GossipPacket =
            serde_json::from_slice(&datagram).unwrap();
        let back: WireTx = serde_json::from_slice(&back.data).unwrap();
        let rebuilt =
            mersennet::crypto::decode_raw_signed_tx(&hex::decode(back.raw.unwrap()).unwrap())
                .unwrap();
        assert_eq!(
            rebuilt.tx.canonical_hash(),
            signed.tx.canonical_hash(),
            "{what}"
        );
        assert_eq!(rebuilt.tx.from, signed.tx.from, "{what}");
        assert_eq!(rebuilt.tx.data, signed.tx.data, "{what}");
    }
}
