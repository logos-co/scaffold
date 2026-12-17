//! Deterministic block and clock context for test-node replay.
//!
//! Sequencer execution uses real block ids and wall-clock timestamps.
//! Clock-sensitive programs need the exact sequencer context to compare
//! state correctly, so tests must be able to observe blocks (including
//! empty post-genesis blocks, which still advance clock state via the
//! mandatory clock transaction) and read the clock accounts at a stable
//! boundary.
//!
//! Wire facts this module is built on (pinned LEZ v0.4 sequencer):
//!
//! - A block is borsh: header (`block_id: u64`, two 32-byte hashes,
//!   `timestamp: u64` — 80 bytes), then the body: `Vec<LeeTransaction>` (u32
//!   count + transactions) and `Vec<TransactionReceipt>` (one per user
//!   transaction), then a 1-byte bedrock status.
//! - `LeeTransaction` is a borsh enum: tag 0 = `Public`, 1 =
//!   `PrivacyPreserving`. A `Public` transaction is a message — the public
//!   context (actor → authority map, authorized accounts, promotions, private
//!   signers), the root call (`to` actor, message bytes), nonces, an optional
//!   64-byte fee declaration and the admission evidence — then a witness set
//!   of `(auth_data, next key state)` entries. Every element has a fixed or
//!   length-prefixed shape, so the transaction's span — and so its hash
//!   (`sha256` of the variant bytes) — can be recovered without the upstream
//!   types. `PrivacyPreserving` transactions carry nested proof structures;
//!   the walker stops there and reports the block as partially parsed.
//! - Every block ends with two fee-exempt system transactions: the fee
//!   distribution and the clock tick (a call to the clock program's account,
//!   `/LEZ/ClockProgramAccount/0000000`). Wallet-submitted transactions
//!   always declare a fee, which is how user transactions are told apart.
//!   The genesis block (id 1, timestamp 0) carries the chain's setup
//!   transactions instead.
//! - The clock state is `ClockAccountData { block_id: u64, timestamp: u64 }`
//!   (borsh), held by the clock program's account.

use std::time::{Duration, Instant};

use crate::sha256_hex;
use serde::Serialize;
use serde_json::{json, Value};

use super::client::{parse_block_prefix, BlockContext, RpcError, TestNodeClient};
use super::GENESIS_BLOCK_ID;

/// Borsh size of the block header (`u64` + 32 + 32 + `u64`).
const BLOCK_HEADER_LEN: usize = 8 + 32 + 32 + 8;

/// The clock program's account id (raw 32-byte value; base58 on the RPC
/// wire). Its actor state holds the clock.
pub const CLOCK_ACCOUNT_RAW_IDS: [&[u8; 32]; 1] = [CLOCK_PROGRAM_ACCOUNT_RAW_ID];

/// Base58 account ids of the clock accounts, as used by `getAccount`.
pub fn clock_account_ids() -> Vec<String> {
    CLOCK_ACCOUNT_RAW_IDS
        .iter()
        .map(|raw| bs58::encode(raw).into_string())
        .collect()
}

/// Kind of a transaction inside a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TxKind {
    Public,
    PrivacyPreserving,
}

/// One parsed transaction inside a block.
#[derive(Clone, Debug, Serialize)]
pub struct TxSummary {
    /// `sha256` of the transaction's borsh variant bytes — the same value
    /// the sequencer returns from `sendTransaction`.
    pub hash: String,
    pub kind: TxKind,
    /// `true` when this is the sequencer's clock tick (a call to the clock
    /// program's account).
    pub is_clock: bool,
    /// `true` when the transaction declares a fee: a user transaction, as
    /// opposed to the fee-exempt system and genesis ones.
    pub is_user: bool,
}

/// Observable facts about one block.
#[derive(Clone, Debug, Serialize)]
pub struct BlockInfo {
    pub block_id: u64,
    pub timestamp: u64,
    /// Total number of transactions in the block body.
    pub transaction_count: u32,
    /// `true` for the genesis block: an empty block (LEZ ≤ v0.2.3), or block
    /// 1 at timestamp 0 (v0.2.4+, whose genesis carries setup transactions).
    /// Tests must not replay it.
    pub is_genesis: bool,
    /// `true` when the block carries the mandatory sequencer clock
    /// transaction (every post-genesis block; empty blocks still advance
    /// clock state through it).
    pub has_clock_transaction: bool,
    /// `true` when the block carries at least one user transaction beyond
    /// the clock transaction. Always `false` for genesis.
    pub has_user_transactions: bool,
    /// Per-transaction summaries, in block order. May be shorter than
    /// `transaction_count` when `fully_parsed` is `false`.
    pub transactions: Vec<TxSummary>,
    /// `false` when the block contains a privacy-preserving transaction,
    /// whose nested proof layout this client intentionally does not walk;
    /// `transactions` then covers only the prefix before it.
    pub fully_parsed: bool,
}

/// Block range request (inclusive).
#[derive(Clone, Copy, Debug)]
pub struct BlockRange {
    pub from: u64,
    pub to: u64,
}

/// One clock account's state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClockAccount {
    /// Base58 account id.
    pub account_id: String,
    pub balance: u128,
    pub nonce: u128,
    /// `ClockAccountData.block_id` parsed from the account data — the block
    /// the clock last ticked at (granularity depends on the account).
    pub block_id: Option<u64>,
    /// `ClockAccountData.timestamp` parsed from the account data.
    pub timestamp: Option<u64>,
}

/// All clock accounts read at one consistent block boundary.
#[derive(Clone, Debug, Serialize)]
pub struct ClockSnapshot {
    /// Head block id the snapshot was read at (identical before and after
    /// the reads for stable snapshots).
    pub read_block_id: u64,
    pub accounts: Vec<ClockAccount>,
}

/// How to read the clock.
#[derive(Clone, Copy, Debug)]
pub enum ClockReadMode {
    /// One read at the current head; the head may tick mid-read.
    Latest,
    /// Keep sampling until `samples` consecutive reads observe the same
    /// head and identical clock accounts, or `timeout` elapses (returned as
    /// a retryable error).
    Stable { samples: u32, timeout: Duration },
}

impl TestNodeClient {
    /// Current head block with parsed transaction summaries.
    pub fn block_head(&self) -> Result<BlockInfo, RpcError> {
        let head = self.last_block_id()?;
        self.block_info(head)?.ok_or_else(|| RpcError::Other {
            operation: "getBlock".to_string(),
            message: format!("head block {head} reported by getLastBlockId is not available"),
        })
    }

    /// One block's info; `None` for an unknown id.
    pub fn block_info(&self, block_id: u64) -> Result<Option<BlockInfo>, RpcError> {
        let Some(bytes) = self.block_bytes(block_id)? else {
            return Ok(None);
        };
        parse_block_info(&bytes)
            .map(Some)
            .map_err(|message| RpcError::Other {
                operation: "getBlock".to_string(),
                message: format!("block {block_id}: {message}"),
            })
    }

    /// Inclusive block range. Fails with a targeted error when a block in
    /// the range is not available.
    pub fn blocks(&self, range: BlockRange) -> Result<Vec<BlockInfo>, RpcError> {
        if range.to < range.from {
            return Err(RpcError::Other {
                operation: "getBlockRange".to_string(),
                message: format!("invalid range: from={} > to={}", range.from, range.to),
            });
        }
        let mut blocks = Vec::new();
        for block_id in range.from..=range.to {
            match self.block_info(block_id)? {
                Some(info) => blocks.push(info),
                None => {
                    return Err(RpcError::Other {
                        operation: "getBlock".to_string(),
                        message: format!("block {block_id} not found on the node"),
                    })
                }
            }
        }
        Ok(blocks)
    }

    /// Wait until `count` blocks exist after `after_block` and return them.
    /// Lets tests wait for a known number of blocks past a submission
    /// boundary.
    pub fn wait_blocks(
        &self,
        after_block: u64,
        count: u64,
        timeout: Duration,
    ) -> Result<Vec<BlockInfo>, RpcError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + timeout;
        let target = after_block + count;
        loop {
            let head = self.last_block_id()?;
            if head >= target {
                return self.blocks(BlockRange {
                    from: after_block + 1,
                    to: target,
                });
            }
            if Instant::now() >= deadline {
                return Err(RpcError::Other {
                    operation: "waitBlocks".to_string(),
                    message: format!(
                        "timed out after {}s waiting for block {target} (head={head})",
                        timeout.as_secs()
                    ),
                });
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Read all clock accounts. `Latest` reads once at the current head;
    /// `Stable` provides a read barrier against the always-ticking
    /// sequencer clock by requiring consecutive identical samples.
    pub fn clock_snapshot(&self, mode: ClockReadMode) -> Result<ClockSnapshot, RpcError> {
        match mode {
            ClockReadMode::Latest => self.read_clock_once(),
            ClockReadMode::Stable { samples, timeout } => {
                let needed = samples.max(2);
                let deadline = Instant::now() + timeout;
                let mut previous: Option<ClockSnapshot> = None;
                let mut consecutive = 0_u32;
                loop {
                    let snapshot = self.read_clock_once()?;
                    match &previous {
                        Some(prev)
                            if prev.read_block_id == snapshot.read_block_id
                                && prev.accounts == snapshot.accounts =>
                        {
                            consecutive += 1;
                            if consecutive + 1 >= needed {
                                return Ok(snapshot);
                            }
                        }
                        _ => {
                            consecutive = 0;
                            previous = Some(snapshot);
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err(RpcError::Other {
                            operation: "clockWaitStable".to_string(),
                            message: format!(
                                "no stable clock snapshot within {}s ({needed} identical \
                                 consecutive samples required); retry with a longer timeout",
                                timeout.as_secs()
                            ),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    /// One clock read with a consistency check: the head must be identical
    /// before and after the account reads, otherwise the read is retried
    /// (bounded number of attempts).
    fn read_clock_once(&self) -> Result<ClockSnapshot, RpcError> {
        for _ in 0..5 {
            let head_before = self.last_block_id()?;
            let mut accounts = Vec::new();
            for account_id in clock_account_ids() {
                accounts.push(self.clock_account(&account_id)?);
            }
            let head_after = self.last_block_id()?;
            if head_before == head_after {
                return Ok(ClockSnapshot {
                    read_block_id: head_after,
                    accounts,
                });
            }
        }
        Err(RpcError::Other {
            operation: "clockRead".to_string(),
            message: "head kept advancing during clock reads; retry (the node is producing \
                      blocks faster than the read loop)"
                .to_string(),
        })
    }

    fn clock_account(&self, account_id: &str) -> Result<ClockAccount, RpcError> {
        let result = self.call("getAccount", json!([account_id]))?;
        parse_clock_account(account_id, &result).map_err(|message| RpcError::Other {
            operation: "getAccount".to_string(),
            message: format!("clock account {account_id}: {message}"),
        })
    }
}

fn parse_clock_account(account_id: &str, value: &Value) -> Result<ClockAccount, String> {
    if value.is_null() {
        return Ok(ClockAccount {
            account_id: account_id.to_string(),
            balance: 0,
            nonce: 0,
            block_id: None,
            timestamp: None,
        });
    }
    let nonce = read_u128(value.get("nonce")).ok_or("missing numeric `nonce`")?;
    // The clock state is the account's one 16-byte actor state:
    // ClockAccountData { block_id: u64, timestamp: u64 } — borsh.
    let state: Option<Vec<u8>> = value
        .get("data")
        .and_then(|data| data.get("actor_states"))
        .and_then(Value::as_object)
        .and_then(|states| {
            states.values().find_map(|bytes| {
                let bytes: Vec<u8> = bytes
                    .as_array()?
                    .iter()
                    .map(|item| item.as_u64().and_then(|b| u8::try_from(b).ok()))
                    .collect::<Option<_>>()?;
                (bytes.len() == 16).then_some(bytes)
            })
        });
    let (block_id, timestamp) = match state {
        Some(data) => (
            Some(u64::from_le_bytes(data[0..8].try_into().unwrap())),
            Some(u64::from_le_bytes(data[8..16].try_into().unwrap())),
        ),
        None => (None, None),
    };
    Ok(ClockAccount {
        account_id: account_id.to_string(),
        balance: 0,
        nonce,
        block_id,
        timestamp,
    })
}

pub(super) fn read_u128(value: Option<&Value>) -> Option<u128> {
    let value = value?;
    if let Some(number) = value.as_u64() {
        return Some(u128::from(number));
    }
    // serde_json supports 128-bit integers natively; route through
    // serde to cover balances beyond u64.
    serde_json::from_value::<u128>(value.clone()).ok()
}

/// Parse a borsh-encoded block into [`BlockInfo`].
pub(crate) fn parse_block_info(block_bytes: &[u8]) -> Result<BlockInfo, String> {
    let BlockContext {
        block_id,
        timestamp,
    } = parse_block_prefix(block_bytes).ok_or("payload too short for the block header")?;

    let count_bytes = block_bytes
        .get(BLOCK_HEADER_LEN..BLOCK_HEADER_LEN + 4)
        .ok_or("payload too short for the transaction count")?;
    let transaction_count = u32::from_le_bytes(count_bytes.try_into().unwrap());

    let mut transactions = Vec::new();
    let mut fully_parsed = true;
    let mut offset = BLOCK_HEADER_LEN + 4;
    for _ in 0..transaction_count {
        match parse_transaction_span(block_bytes, offset)? {
            Some((summary, next_offset)) => {
                transactions.push(summary);
                offset = next_offset;
            }
            None => {
                // Privacy-preserving transaction: nested proof layout is
                // intentionally not walked.
                fully_parsed = false;
                break;
            }
        }
    }

    let is_genesis = block_id == GENESIS_BLOCK_ID && timestamp == 0;
    // Genesis initialises the clock; it is not a tick a replay should apply.
    let has_clock_transaction = !is_genesis;
    // Every other block ends with the fee and clock system transactions, so
    // anything beyond those two is a user transaction — which is also what
    // the parsed fee declarations say when the walk got that far.
    let has_user_transactions =
        !is_genesis && (transactions.iter().any(|tx| tx.is_user) || transaction_count > 2);

    Ok(BlockInfo {
        block_id,
        timestamp,
        transaction_count,
        is_genesis,
        has_clock_transaction,
        has_user_transactions,
        transactions,
        fully_parsed,
    })
}

/// Account id of the clock program (raw bytes; base58 on the RPC wire).
pub const CLOCK_PROGRAM_ACCOUNT_RAW_ID: &[u8; 32] = b"/LEZ/ClockProgramAccount/0000000";

/// Borsh sizes of the fixed-shape elements a public transaction carries.
const ACCOUNT_ID_LEN: usize = 32;
const ACTOR_LEN: usize = 2 * ACCOUNT_ID_LEN;
const KEY_STATE_LEN: usize = 1 + 32;
const FEE_DECLARATION_LEN: usize = ACCOUNT_ID_LEN + 8 + 8 + 16;

/// Parse one `LeeTransaction` starting at `offset`. Returns the summary and
/// the offset right after the transaction, or `None` for a
/// privacy-preserving transaction (unparsed by design).
fn parse_transaction_span(
    bytes: &[u8],
    offset: usize,
) -> Result<Option<(TxSummary, usize)>, String> {
    let tag = *bytes
        .get(offset)
        .ok_or("payload too short for a transaction tag")?;
    let body_start = offset + 1;

    match tag {
        0 => {
            let mut cursor = body_start;
            // Public context.
            cursor = skip_vec(bytes, cursor, ACTOR_LEN + 1, "actors")?;
            cursor = skip_vec(bytes, cursor, ACCOUNT_ID_LEN, "authorized_accounts")?;
            cursor = skip_vec(bytes, cursor, 8, "promotions")?;
            cursor = skip_vec(bytes, cursor, ACTOR_LEN, "private_signers")?;
            // Root call: `to` actor, then the message bytes.
            let to_account = bytes
                .get(cursor..cursor + ACCOUNT_ID_LEN)
                .ok_or("payload too short for the root call")?;
            let is_clock = to_account == CLOCK_PROGRAM_ACCOUNT_RAW_ID;
            cursor = skip_fixed(bytes, cursor, ACTOR_LEN, "root.to")?;
            cursor = skip_vec(bytes, cursor, 1, "root.message")?;
            // Nonces: map of account id → u128.
            cursor = skip_vec(bytes, cursor, ACCOUNT_ID_LEN + 16, "nonces")?;
            // Fee declaration: Option<FeeDeclaration>.
            let has_fee = match bytes.get(cursor) {
                Some(0) => false,
                Some(1) => true,
                Some(other) => return Err(format!("invalid fee option tag {other}")),
                None => return Err("payload too short for the fee".to_string()),
            };
            cursor += 1;
            if has_fee {
                cursor = skip_fixed(bytes, cursor, FEE_DECLARATION_LEN, "fee")?;
            }
            // Admission evidence: Vec<enum { Key(33), Pda { 32, 32 } }>.
            let evidence = read_vec_len(bytes, cursor, "admission_evidence")?;
            cursor += 4;
            for _ in 0..evidence {
                cursor = match bytes.get(cursor) {
                    Some(0) => skip_fixed(bytes, cursor + 1, KEY_STATE_LEN, "evidence key")?,
                    Some(1) => skip_fixed(bytes, cursor + 1, 2 * 32, "evidence pda")?,
                    Some(other) => return Err(format!("invalid evidence tag {other}")),
                    None => return Err("payload too short for evidence".to_string()),
                };
            }
            // Witness set: Vec<(auth_data: Vec<u8>, next: key state)>.
            let witnesses = read_vec_len(bytes, cursor, "witness_set")?;
            cursor += 4;
            for _ in 0..witnesses {
                cursor = skip_vec(bytes, cursor, 1, "auth_data")?;
                cursor = skip_fixed(bytes, cursor, KEY_STATE_LEN, "next key state")?;
            }

            Ok(Some((
                TxSummary {
                    hash: sha256_hex(&bytes[body_start..cursor]),
                    kind: TxKind::Public,
                    is_clock,
                    is_user: has_fee,
                },
                cursor,
            )))
        }
        1 => Ok(None),
        other => Err(format!("unknown transaction tag {other}")),
    }
}

fn read_vec_len(bytes: &[u8], offset: usize, field: &str) -> Result<u32, String> {
    let span = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("payload too short for `{field}` length"))?;
    Ok(u32::from_le_bytes(span.try_into().unwrap()))
}

fn skip_vec(
    bytes: &[u8],
    offset: usize,
    element_size: usize,
    field: &str,
) -> Result<usize, String> {
    let len = read_vec_len(bytes, offset, field)? as usize;
    let end = offset + 4 + len * element_size;
    if bytes.len() < end {
        return Err(format!("payload too short for `{field}` elements"));
    }
    Ok(end)
}

fn skip_fixed(bytes: &[u8], offset: usize, size: usize, field: &str) -> Result<usize, String> {
    let end = offset + size;
    if bytes.len() < end {
        return Err(format!("payload too short for `{field}`"));
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine as _;
    use serde_json::json;

    use super::*;

    /// Real blocks from a LEZ v0.4.1 standalone sequencer (`getBlock`):
    /// the genesis block and an empty post-genesis one. The walker must get
    /// through every transaction in both, or the layout drifted.
    fn real_block(b64: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .unwrap()
    }

    #[test]
    fn walks_real_lez_v0_4_1_blocks() {
        let genesis =
            parse_block_info(&real_block(include_str!("fixtures/lez-v0.4.1-block-1.b64"))).unwrap();
        assert!(genesis.is_genesis);
        assert!(genesis.fully_parsed, "{genesis:?}");
        assert_eq!(
            genesis.transactions.len(),
            genesis.transaction_count as usize
        );
        assert!(!genesis.has_user_transactions);

        let empty =
            parse_block_info(&real_block(include_str!("fixtures/lez-v0.4.1-block-5.b64"))).unwrap();
        assert_eq!(empty.block_id, 5);
        assert!(!empty.is_genesis);
        assert!(empty.fully_parsed, "{empty:?}");
        assert_eq!(
            empty.transaction_count, 2,
            "fee and clock system transactions"
        );
        assert!(empty.transactions[1].is_clock, "{empty:?}");
        assert!(empty.transactions.iter().all(|tx| !tx.is_user));
        assert!(empty.has_clock_transaction);
        assert!(!empty.has_user_transactions);

        // `wallet auth-transfer send` from the dev funder: one user
        // transaction (it declares a fee) ahead of the fee and clock ones.
        let transfer = parse_block_info(&real_block(include_str!(
            "fixtures/lez-v0.4.1-block-user-transfer.b64"
        )))
        .unwrap();
        assert!(transfer.fully_parsed, "{transfer:?}");
        assert_eq!(transfer.transaction_count, 3);
        assert!(transfer.transactions[0].is_user);
        assert_eq!(
            transfer.transactions[0].hash,
            "2d7d17a1472bf32be8db5e3c278b354b28454393c7ab11c02bfc044ef73e6c12",
            "the hash the wallet reported for the transfer"
        );
        assert!(transfer.has_user_transactions);
    }
    use crate::testnode::test_support::FakeNode;

    /// Borsh-encode a synthetic Public transaction with the given account
    /// ids; returns the full enum encoding (tag + body).
    /// A public transaction in the LEZ v0.4 layout calling `to_account`,
    /// with or without a fee declaration (user vs system transaction).
    fn fake_public_tx(to_account: [u8; 32], fee: bool) -> Vec<u8> {
        let mut tx = vec![0_u8]; // tag: Public
        tx.extend_from_slice(&1_u32.to_le_bytes()); // one actor
        tx.extend_from_slice(&[0x33; 64]);
        tx.push(1); // Authority::Signer
        tx.extend_from_slice(&0_u32.to_le_bytes()); // authorized_accounts
        tx.extend_from_slice(&0_u32.to_le_bytes()); // promotions
        tx.extend_from_slice(&0_u32.to_le_bytes()); // private_signers
        tx.extend_from_slice(&to_account); // root.to account
        tx.extend_from_slice(&[0x44; 32]); // root.to program
        tx.extend_from_slice(&3_u32.to_le_bytes()); // message bytes
        tx.extend_from_slice(&[7, 8, 9]);
        tx.extend_from_slice(&1_u32.to_le_bytes()); // one nonce
        tx.extend_from_slice(&[0x55; 48]);
        if fee {
            tx.push(1);
            tx.extend_from_slice(&[0x66; 64]);
        } else {
            tx.push(0);
        }
        tx.extend_from_slice(&2_u32.to_le_bytes()); // evidence: key, pda
        tx.push(0);
        tx.extend_from_slice(&[0x77; 33]);
        tx.push(1);
        tx.extend_from_slice(&[0x88; 64]);
        tx.extend_from_slice(&1_u32.to_le_bytes()); // one witness entry
        tx.extend_from_slice(&64_u32.to_le_bytes());
        tx.extend_from_slice(&[0x99; 64]);
        tx.extend_from_slice(&[0xAA; 33]);
        tx
    }

    fn fake_clock_tx() -> Vec<u8> {
        fake_public_tx(*CLOCK_PROGRAM_ACCOUNT_RAW_ID, false)
    }

    fn fake_block(block_id: u64, timestamp: u64, txs: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&block_id.to_le_bytes());
        bytes.extend_from_slice(&[0xAA; 32]);
        bytes.extend_from_slice(&[0xBB; 32]);
        bytes.extend_from_slice(&timestamp.to_le_bytes());
        bytes.extend_from_slice(&(txs.len() as u32).to_le_bytes());
        for tx in txs {
            bytes.extend_from_slice(tx);
        }
        bytes.extend_from_slice(&0_u32.to_le_bytes()); // receipts
        bytes.push(0); // bedrock status
        bytes
    }

    #[test]
    fn user_transactions_are_distinguished_from_system_ones() {
        let user_tx = fake_public_tx([0x55; 32], true);
        let fee_tx = fake_public_tx([0x12; 32], false);
        let info = parse_block_info(&fake_block(
            7,
            1_700_000_001_000,
            &[user_tx.clone(), fee_tx, fake_clock_tx()],
        ))
        .unwrap();

        assert!(info.fully_parsed);
        assert!(info.has_user_transactions);
        assert_eq!(info.transactions.len(), 3);
        assert!(info.transactions[0].is_user && !info.transactions[0].is_clock);
        assert!(!info.transactions[1].is_user);
        assert!(info.transactions[2].is_clock);
        // Hashes are sha256 over the variant bytes (without the enum tag).
        assert_eq!(info.transactions[0].hash, sha256_hex(&user_tx[1..]));
    }

    #[test]
    fn privacy_preserving_tx_marks_block_partially_parsed() {
        let pp_tx = vec![1_u8, 0xDE, 0xAD]; // tag 1 + opaque bytes
        let info = parse_block_info(&fake_block(
            9,
            1_700_000_002_000,
            &[pp_tx, fake_public_tx([0x12; 32], false), fake_clock_tx()],
        ))
        .unwrap();
        assert!(!info.fully_parsed);
        assert_eq!(info.transaction_count, 3);
        assert!(info.transactions.is_empty());
        assert!(info.has_user_transactions);
    }

    #[test]
    fn clock_account_ids_are_base58_of_raw_constants() {
        let ids = clock_account_ids();
        assert_eq!(ids.len(), 1);
        for (id, raw) in ids.iter().zip(CLOCK_ACCOUNT_RAW_IDS) {
            assert_eq!(bs58::decode(id).into_vec().unwrap(), raw.to_vec());
        }
    }

    #[test]
    fn blocks_range_and_head_round_trip_over_rpc() {
        let block5 = fake_block(5, 500, &[fake_clock_tx()]);
        let block6 = fake_block(6, 600, &[fake_clock_tx()]);
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let block5_b64 = b64(&block5);
        let block6_b64 = b64(&block6);

        let node = FakeNode::start(move |method, params| match method {
            "getLastBlockId" => json!(6),
            "getBlock" => match params[0].as_u64().unwrap() {
                5 => json!(block5_b64.clone()),
                6 => json!(block6_b64.clone()),
                _ => serde_json::Value::Null,
            },
            other => panic!("unexpected method {other}"),
        });

        let client = TestNodeClient::new(&node.url);
        let head = client.block_head().unwrap();
        assert_eq!(head.block_id, 6);
        assert_eq!(head.timestamp, 600);

        let blocks = client.blocks(BlockRange { from: 5, to: 6 }).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].block_id, 5);

        let err = client.blocks(BlockRange { from: 6, to: 7 }).unwrap_err();
        assert!(err.message().contains("block 7 not found"), "{err}");
    }

    #[test]
    fn wait_blocks_returns_blocks_after_boundary() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        let head = Arc::new(AtomicU64::new(3));
        let head_for_node = head.clone();

        let block4 = fake_block(4, 400, &[fake_clock_tx()]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&block4);

        let node = FakeNode::start(move |method, params| match method {
            "getLastBlockId" => json!(head_for_node.fetch_add(1, Ordering::Relaxed)),
            "getBlock" => match params[0].as_u64().unwrap() {
                4 => json!(b64.clone()),
                _ => serde_json::Value::Null,
            },
            other => panic!("unexpected method {other}"),
        });

        let client = TestNodeClient::new(&node.url);
        let blocks = client.wait_blocks(3, 1, Duration::from_secs(5)).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id, 4);
    }

    #[test]
    fn clock_snapshot_reads_all_clock_accounts() {
        let node = FakeNode::start(|method, params| match method {
            "getLastBlockId" => json!(12),
            "getAccount" => {
                let account_id = params[0].as_str().unwrap();
                assert!(clock_account_ids().contains(&account_id.to_string()));
                // ClockAccountData { block_id: 11, timestamp: 999 }
                let mut data = Vec::new();
                data.extend_from_slice(&11_u64.to_le_bytes());
                data.extend_from_slice(&999_u64.to_le_bytes());
                json!({
                    "nonce": 4,
                    "data": { "actor_states": { "7timEoFDdtDAjQdKWNB5GFAHBAtZy6j1hfu6UKvjoki2": data } },
                })
            }
            other => panic!("unexpected method {other}"),
        });

        let client = TestNodeClient::new(&node.url);
        let snapshot = client.clock_snapshot(ClockReadMode::Latest).unwrap();
        assert_eq!(snapshot.read_block_id, 12);
        assert_eq!(snapshot.accounts.len(), 1);
        for account in &snapshot.accounts {
            assert_eq!(account.block_id, Some(11));
            assert_eq!(account.timestamp, Some(999));
            assert_eq!(account.nonce, 4);
        }
    }

    #[test]
    fn stable_clock_read_times_out_when_head_keeps_ticking() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        let counter = Arc::new(AtomicU64::new(0));
        let counter_for_node = counter.clone();

        let node = FakeNode::start(move |method, _| match method {
            // Head changes on every read — never stable.
            "getLastBlockId" => json!(counter_for_node.fetch_add(1, Ordering::Relaxed)),
            "getAccount" => json!({
                "program_owner": [0,0,0,0,0,0,0,0],
                "balance": 0,
                "data": [],
                "nonce": 0,
            }),
            other => panic!("unexpected method {other}"),
        });

        let client = TestNodeClient::new(&node.url);
        let err = client
            .clock_snapshot(ClockReadMode::Stable {
                samples: 2,
                timeout: Duration::from_millis(300),
            })
            .unwrap_err();
        let message = err.message();
        assert!(
            message.contains("head kept advancing") || message.contains("no stable clock"),
            "{message}"
        );
    }
}
