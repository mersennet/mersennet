//! Measure a fresh-process scan of the same synthetic history in separate processes.
//! Run `history_rss write <new-dir>` once, then time `history_rss read <dir>`.
//! Use `read-default` instead of `read` to measure the default node cache.
//! Only use scratch storage. The writer refuses to reuse a directory.
use anyhow::{Context, Result, ensure};
use mersennet::{
    engine::{Block, Receipt},
    state::PersistentState,
};
use std::{env, fs, path::PathBuf};

const BLOCKS: u64 = 49_152;
const CACHE: u64 = 64 << 20;
const MARKER: &str = "history-rss-v1";

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mode = args
        .next()
        .context("expected write, read or read-default")?;
    let path = PathBuf::from(args.next().context("expected scratch directory")?);
    ensure!(args.next().is_none(), "unexpected argument");
    let db = path.join("state");
    let marker = path.join(MARKER);
    if mode == "write" {
        fs::create_dir(&path)?;
        let mut block = Block {
            chain_id: 131071,
            receipts: vec![Receipt {
                success: true,
                gas_used: 0,
                output: vec![0x41; 11 * 1024].into(),
                created_address: None,
                error: None,
                logs: vec![],
            }],
            ..Block::default()
        };
        // Batch fixture creation so per-block fsync does not dominate setup.
        let store = sled::Config::new().path(db).cache_capacity(CACHE).open()?;
        let blocks = store.open_tree("blocks")?;
        for number in 1..=BLOCKS {
            block.number = number;
            blocks.insert(number.to_be_bytes(), serde_json::to_vec(&block)?)?;
        }
        store.flush()?;
        fs::write(marker, BLOCKS.to_string())?;
    } else if mode == "read" || mode == "read-default" {
        ensure!(
            fs::read_to_string(marker)? == BLOCKS.to_string(),
            "wrong fixture"
        );
        let state = if mode == "read-default" {
            PersistentState::open(db)?
        } else {
            PersistentState::open_with_cache(db, CACHE)?
        };
        for number in 1..=BLOCKS {
            let block = state.load_block(number)?.context("missing block")?;
            ensure!(block.number == number, "unexpected block height");
            ensure!(
                block
                    .receipts
                    .first()
                    .is_some_and(|r| r.output.len() == 11 * 1024),
                "wrong payload"
            );
        }
    } else {
        anyhow::bail!("expected write, read or read-default");
    }
    println!("{BLOCKS} blocks, {mode:?}");
    Ok(())
}
