//! BCH transactions and blocks in their wire form
//! What: decodes a transaction or block as a node relays it, CashTokens
//! outputs included, and gives it as the JSON BCHN's getrawtransaction
//! (verbose) and getblock (verbosity 2) give, for the fields Pickaxe reads.
//! Why: bchd's gRPC and Knuth's gRPC and Cap'n Proto interfaces answer with
//! raw bytes, while Pickaxe's node code reads BCHN's JSON; one decoder lets
//! every interface feed the same code.
//! Look here if: a node over gRPC or Cap'n Proto loses the PHOTON baton, or
//! a transaction's JSON differs from what BCHN gives for it.

use crate::proof::hash256;
use serde_json::{json, Map, Value};

/// A hash as nodes show it: its bytes reversed, in hex.
pub(crate) fn display_hex(hash: &[u8; 32]) -> String {
    let mut reversed = *hash;
    reversed.reverse();
    hex::encode(reversed)
}

/// A hash as nodes show it, back in wire order.
pub(crate) fn hash_from_display(text: &str) -> Result<[u8; 32], String> {
    let mut hash: [u8; 32] = hex::decode(text)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| format!("not a 32-byte hash: {text}"))?;
    hash.reverse();
    Ok(hash)
}

/// A satoshi amount as BCHN writes it: BCH with 8 decimals, as a JSON
/// number parsed the way a BCHN answer is.
pub(crate) fn bch_json(sats: u64) -> Value {
    let text = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or("the data ends early")?;
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().unwrap_or([0; 4]),
        ))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().unwrap_or([0; 8]),
        ))
    }

    fn hash(&mut self) -> Result<[u8; 32], String> {
        Ok(self.take(32)?.try_into().unwrap_or([0; 32]))
    }

    /// A CompactSize number, in its shortest form only.
    fn compact(&mut self) -> Result<u64, String> {
        let first = self.u8()?;
        let (value, least) = match first {
            0xfd => (
                u64::from(u16::from_le_bytes(
                    self.take(2)?.try_into().unwrap_or([0; 2]),
                )),
                0xfd,
            ),
            0xfe => (u64::from(self.u32()?), 0x1_0000),
            0xff => (self.u64()?, 0x1_0000_0000),
            small => return Ok(u64::from(small)),
        };
        if value < least {
            return Err("a number is not in its shortest form".into());
        }
        Ok(value)
    }

    /// A length-prefixed byte string, no longer than the data left.
    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let length = self.compact()?;
        let length = usize::try_from(length).map_err(|_| "a length is too large")?;
        self.take(length)
    }
}

/// An NFT's capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capability {
    None,
    Mutable,
    Minting,
}

impl Capability {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Mutable => "mutable",
            Self::Minting => "minting",
        }
    }
}

/// The CashTokens an output carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    /// The category in wire order.
    pub category: [u8; 32],
    /// The fungible amount, 0 for none.
    pub amount: u64,
    pub nft: Option<(Capability, Vec<u8>)>,
}

/// CashTokens' prefix byte, before an output's locking bytecode.
const PREFIX_TOKEN: u8 = 0xef;
const HAS_COMMITMENT_LENGTH: u8 = 0x40;
const HAS_NFT: u8 = 0x20;
const HAS_AMOUNT: u8 = 0x10;
const RESERVED_BIT: u8 = 0x80;
/// The longest NFT commitment since the 2026 upgrade.
const MAX_COMMITMENT: usize = 128;
/// The largest fungible amount.
const MAX_AMOUNT: u64 = i64::MAX as u64;

/// Splits an output's script into its token and its locking bytecode
/// (CHIP-2022-02 CashTokens). A script without the prefix has no token.
pub(crate) fn split_token(script: &[u8]) -> Result<(Option<Token>, &[u8]), String> {
    if script.first() != Some(&PREFIX_TOKEN) {
        return Ok((None, script));
    }
    let mut reader = Reader {
        bytes: script,
        at: 1,
    };
    let category = reader.hash()?;
    let bitfield = reader.u8()?;
    let capability = match bitfield & 0x0f {
        0 => Capability::None,
        1 => Capability::Mutable,
        2 => Capability::Minting,
        _ => return Err("a token has an unknown NFT capability".into()),
    };
    let has_nft = bitfield & HAS_NFT != 0;
    let has_commitment = bitfield & HAS_COMMITMENT_LENGTH != 0;
    let has_amount = bitfield & HAS_AMOUNT != 0;
    if bitfield & RESERVED_BIT != 0
        || (!has_nft && (has_commitment || capability != Capability::None))
        || (!has_nft && !has_amount)
    {
        return Err("a token prefix is malformed".into());
    }
    let commitment = if has_commitment {
        let commitment = reader.bytes()?;
        if commitment.is_empty() || commitment.len() > MAX_COMMITMENT {
            return Err("a token commitment has a bad length".into());
        }
        commitment.to_vec()
    } else {
        Vec::new()
    };
    let amount = if has_amount {
        let amount = reader.compact()?;
        if amount == 0 || amount > MAX_AMOUNT {
            return Err("a token amount is out of range".into());
        }
        amount
    } else {
        0
    };
    let token = Token {
        category,
        amount,
        nft: has_nft.then_some((capability, commitment)),
    };
    Ok((Some(token), &script[reader.at..]))
}

impl Token {
    /// A token given field by field (bchd's gRPC): its prefix is built and
    /// checked as one read from a script would be.
    pub(crate) fn from_parts(
        category: &[u8],
        bitfield: u8,
        commitment: &[u8],
        amount: u64,
    ) -> Result<Self, String> {
        if category.len() != 32 {
            return Err("a token category is not 32 bytes".into());
        }
        let mut prefix = vec![PREFIX_TOKEN];
        prefix.extend_from_slice(category);
        prefix.push(bitfield);
        if bitfield & HAS_COMMITMENT_LENGTH != 0 {
            prefix.extend(crate::reward::compact_uint(commitment.len() as u64));
            prefix.extend_from_slice(commitment);
        }
        if bitfield & HAS_AMOUNT != 0 {
            prefix.extend(crate::reward::compact_uint(amount));
        }
        match split_token(&prefix)? {
            (Some(token), []) => Ok(token),
            _ => Err("a token's fields do not match its bitfield".into()),
        }
    }

    /// BCHN's tokenData: the category as shown, the amount as text.
    pub(crate) fn json(&self) -> Value {
        let mut token = json!({
            "category": display_hex(&self.category),
            "amount": self.amount.to_string(),
        });
        if let Some((capability, commitment)) = &self.nft {
            token["nft"] = json!({
                "capability": capability.name(),
                "commitment": hex::encode(commitment),
            });
        }
        token
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Input {
    /// The spent transaction in wire order.
    pub prev: [u8; 32],
    pub vout: u32,
    pub script: Vec<u8>,
    pub sequence: u32,
}

impl Input {
    fn is_coinbase(&self) -> bool {
        self.prev == [0; 32] && self.vout == u32::MAX
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub value: u64,
    pub token: Option<Token>,
    /// The locking bytecode, without the token prefix.
    pub locking: Vec<u8>,
}

impl Output {
    /// BCHN's vout entry.
    pub(crate) fn json(&self, n: usize) -> Value {
        let mut output = json!({
            "value": bch_json(self.value),
            "n": n,
            "scriptPubKey": {"hex": hex::encode(&self.locking)},
        });
        if let Some(token) = &self.token {
            output["tokenData"] = token.json();
        }
        output
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Transaction {
    pub version: u32,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
    pub locktime: u32,
    /// Its serialized length.
    pub size: usize,
    /// Its id in wire order.
    pub txid: [u8; 32],
}

fn read_transaction(reader: &mut Reader) -> Result<Transaction, String> {
    let start = reader.at;
    let version = reader.u32()?;
    let input_count = reader.compact()?;
    // Each input takes at least 41 bytes: a count past what is left is bad.
    if input_count > (reader.bytes.len() - reader.at) as u64 / 41 {
        return Err("a transaction claims more inputs than it holds".into());
    }
    let mut inputs = Vec::with_capacity(input_count as usize);
    for _ in 0..input_count {
        inputs.push(Input {
            prev: reader.hash()?,
            vout: reader.u32()?,
            script: reader.bytes()?.to_vec(),
            sequence: reader.u32()?,
        });
    }
    let output_count = reader.compact()?;
    if output_count > (reader.bytes.len() - reader.at) as u64 / 9 {
        return Err("a transaction claims more outputs than it holds".into());
    }
    let mut outputs = Vec::with_capacity(output_count as usize);
    for _ in 0..output_count {
        let value = reader.u64()?;
        let (token, locking) = split_token(reader.bytes()?)?;
        outputs.push(Output {
            value,
            token,
            locking: locking.to_vec(),
        });
    }
    let locktime = reader.u32()?;
    let raw = &reader.bytes[start..reader.at];
    Ok(Transaction {
        version,
        inputs,
        outputs,
        locktime,
        size: raw.len(),
        txid: hash256(raw),
    })
}

/// One transaction, which must use all of `bytes`.
pub(crate) fn decode_transaction(bytes: &[u8]) -> Result<Transaction, String> {
    let mut reader = Reader { bytes, at: 0 };
    let transaction = read_transaction(&mut reader)?;
    if reader.at != bytes.len() {
        return Err("bytes follow the transaction".into());
    }
    Ok(transaction)
}

impl Transaction {
    /// BCHN's verbose transaction; `raw` adds its "hex" as getrawtransaction
    /// gives it (getblock leaves it out).
    pub(crate) fn json(&self, raw: Option<&[u8]>) -> Value {
        let txid = display_hex(&self.txid);
        let vin: Vec<Value> = self
            .inputs
            .iter()
            .map(|input| {
                if input.is_coinbase() {
                    json!({"coinbase": hex::encode(&input.script), "sequence": input.sequence})
                } else {
                    json!({
                        "txid": display_hex(&input.prev),
                        "vout": input.vout,
                        "scriptSig": {"hex": hex::encode(&input.script)},
                        "sequence": input.sequence,
                    })
                }
            })
            .collect();
        let vout: Vec<Value> = self
            .outputs
            .iter()
            .enumerate()
            .map(|(n, output)| output.json(n))
            .collect();
        let mut object = Map::new();
        object.insert("txid".into(), json!(txid));
        object.insert("hash".into(), json!(txid));
        object.insert("version".into(), json!(self.version));
        object.insert("size".into(), json!(self.size));
        object.insert("locktime".into(), json!(self.locktime));
        object.insert("vin".into(), Value::Array(vin));
        object.insert("vout".into(), Value::Array(vout));
        if let Some(raw) = raw {
            object.insert("hex".into(), json!(hex::encode(raw)));
        }
        Value::Object(object)
    }
}

/// An 80-byte block header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header(pub [u8; 80]);

impl Header {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        Ok(Self(
            bytes
                .get(..80)
                .and_then(|header| header.try_into().ok())
                .ok_or("a block header is shorter than 80 bytes")?,
        ))
    }

    /// Its hash in wire order.
    pub(crate) fn hash(&self) -> [u8; 32] {
        hash256(&self.0)
    }

    /// The previous block in wire order.
    pub(crate) fn previous(&self) -> [u8; 32] {
        self.0[4..36].try_into().unwrap_or([0; 32])
    }

    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.0[at..at + 4].try_into().unwrap_or([0; 4]))
    }

    pub(crate) fn time(&self) -> u32 {
        self.word(68)
    }

    /// BCHN's verbose header (getblockheader): `confirmations` only when
    /// the interface tells it, as a block off the best chain has none.
    pub(crate) fn json(&self, height: u64, confirmations: Option<i64>) -> Value {
        let mut merkle: [u8; 32] = self.0[36..68].try_into().unwrap_or([0; 32]);
        merkle.reverse();
        let mut object = Map::new();
        object.insert("hash".into(), json!(display_hex(&self.hash())));
        if let Some(confirmations) = confirmations {
            object.insert("confirmations".into(), json!(confirmations));
        }
        object.insert("height".into(), json!(height));
        object.insert("version".into(), json!(self.word(0) as i32));
        object.insert("merkleroot".into(), json!(hex::encode(merkle)));
        object.insert("time".into(), json!(self.time()));
        object.insert("nonce".into(), json!(self.word(76)));
        object.insert("bits".into(), json!(format!("{:08x}", self.word(72))));
        if self.previous() != [0; 32] {
            object.insert(
                "previousblockhash".into(),
                json!(display_hex(&self.previous())),
            );
        }
        Value::Object(object)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Block {
    pub header: Header,
    pub transactions: Vec<Transaction>,
    pub size: usize,
}

/// One block, which must use all of `bytes`.
pub(crate) fn decode_block(bytes: &[u8]) -> Result<Block, String> {
    let header = Header::from_bytes(bytes)?;
    let mut reader = Reader { bytes, at: 80 };
    let count = reader.compact()?;
    // A transaction takes at least 60 bytes.
    if count == 0 || count > (bytes.len() - reader.at) as u64 / 60 {
        return Err("a block claims more transactions than it holds".into());
    }
    let mut transactions = Vec::with_capacity(count as usize);
    for _ in 0..count {
        transactions.push(read_transaction(&mut reader)?);
    }
    if reader.at != bytes.len() {
        return Err("bytes follow the block's transactions".into());
    }
    Ok(Block {
        header,
        transactions,
        size: bytes.len(),
    })
}

impl Block {
    /// BCHN's getblock at verbosity 2: the header's fields and every
    /// transaction decoded.
    pub(crate) fn json(&self, height: u64, confirmations: Option<i64>) -> Value {
        let mut block = self.header.json(height, confirmations);
        block["size"] = json!(self.size);
        block["nTx"] = json!(self.transactions.len());
        block["tx"] = Value::Array(
            self.transactions
                .iter()
                .map(|transaction| transaction.json(None))
                .collect(),
        );
        block
    }
}

/// BCHN's getblock at `level` 0 (hex), 1 (txids) or 2 (decoded).
pub(crate) fn block_json(
    raw: &[u8],
    level: u64,
    height: u64,
    confirmations: Option<i64>,
) -> Result<Value, String> {
    if level == 0 {
        return Ok(json!(hex::encode(raw)));
    }
    let block = decode_block(raw)?;
    let mut shown = block.json(height, confirmations);
    if level == 1 {
        shown["tx"] = block
            .transactions
            .iter()
            .map(|transaction| json!(display_hex(&transaction.txid)))
            .collect();
    }
    Ok(shown)
}

/// The bytes of the transaction `txid` in a block, if it is there.
pub(crate) fn transaction_in_block(raw: &[u8], txid: &[u8; 32]) -> Result<Option<Vec<u8>>, String> {
    let block = decode_block(raw)?;
    // Transactions follow the header and their count, back to back.
    let mut offset = 80 + compact_length(raw[80]);
    for transaction in &block.transactions {
        if transaction.txid == *txid {
            return Ok(Some(raw[offset..offset + transaction.size].to_vec()));
        }
        offset += transaction.size;
    }
    Ok(None)
}

/// The length of a compact-size number from its first byte.
fn compact_length(first: u8) -> usize {
    match first {
        0xfd => 3,
        0xfe => 5,
        0xff => 9,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: Bitcoin's genesis block, which BCH shares, decoded and shown as
    // BCHN shows it.
    // Why: its hash, coinbase and output are known by heart, so the
    // decoder's byte order and JSON are checked against a fixed truth.
    // Look here if: a decoded block's hash or a txid comes out reversed.
    const GENESIS: &str = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c0101000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";

    #[test]
    fn the_genesis_block_decodes_as_bchn_shows_it() {
        let bytes = hex::decode(GENESIS).unwrap();
        let block = decode_block(&bytes).unwrap();
        let shown = block.json(0, Some(1));
        assert_eq!(
            shown["hash"],
            "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
        );
        assert!(shown.get("previousblockhash").is_none());
        assert_eq!(shown["time"], 1231006505);
        assert_eq!(shown["bits"], "1d00ffff");
        assert_eq!(shown["nTx"], 1);
        let coinbase = &shown["tx"][0];
        assert_eq!(
            coinbase["txid"],
            "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
        );
        assert!(coinbase["vin"][0]["coinbase"]
            .as_str()
            .unwrap()
            .starts_with("04ffff001d"));
        assert_eq!(coinbase["vout"][0]["value"], json!(50.0));
        assert_eq!(coinbase["vout"][0]["n"], 0);
        assert!(coinbase["vout"][0].get("tokenData").is_none());
        assert_eq!(
            crate::fee::bch_value_to_sats(&coinbase["vout"][0]["value"]).unwrap(),
            5_000_000_000
        );
    }

    #[test]
    fn a_block_with_trailing_bytes_or_a_short_transaction_is_refused() {
        let mut bytes = hex::decode(GENESIS).unwrap();
        bytes.push(0);
        assert!(decode_block(&bytes).is_err());
        bytes.truncate(bytes.len() - 2);
        assert!(decode_block(&bytes).is_err());
    }

    fn token_script(bitfield: u8, rest: &[u8]) -> Vec<u8> {
        let mut script = vec![PREFIX_TOKEN];
        script.extend(1..=32u8);
        script.push(bitfield);
        script.extend_from_slice(rest);
        script.extend_from_slice(&[0x51]);
        script
    }

    #[test]
    fn token_prefixes_split_as_cashtokens_defines_them() {
        // A mutable NFT with a 2-byte commitment and 1,000 fungible tokens.
        let script = token_script(0x71, &[0x02, 0xaa, 0xbb, 0xfd, 0xe8, 0x03]);
        let (token, locking) = split_token(&script).unwrap();
        let token = token.unwrap();
        assert_eq!(locking, [0x51]);
        assert_eq!(token.amount, 1000);
        assert_eq!(token.nft, Some((Capability::Mutable, vec![0xaa, 0xbb])));
        let shown = token.json();
        let mut category: Vec<u8> = (1..=32u8).collect();
        category.reverse();
        assert_eq!(shown["category"], hex::encode(category));
        assert_eq!(shown["amount"], "1000");
        assert_eq!(shown["nft"]["capability"], "mutable");
        assert_eq!(shown["nft"]["commitment"], "aabb");

        // Fungible only, and an NFT with no commitment.
        let (fungible, _) = split_token(&token_script(0x10, &[0x05])).unwrap();
        assert_eq!(fungible.unwrap().json().get("nft"), None);
        let (nft, _) = split_token(&token_script(0x22, &[])).unwrap();
        assert_eq!(nft.unwrap().nft, Some((Capability::Minting, vec![])));

        // No prefix: the whole script is the locking bytecode.
        assert_eq!(
            split_token(&[0x76, 0xa9]).unwrap(),
            (None, &[0x76, 0xa9][..])
        );
    }

    #[test]
    fn malformed_token_prefixes_are_refused() {
        for (bitfield, rest) in [
            (0x80 | 0x10, &[0x01][..]),             // reserved bit
            (0x00, &[][..]),                        // neither NFT nor amount
            (0x01 | 0x10, &[0x01][..]),             // a capability without an NFT
            (0x40 | 0x10, &[0x01, 0xaa, 0x01][..]), // a commitment without an NFT
            (0x23, &[][..]),                        // an unknown capability
            (0x10, &[0x00][..]),                    // a zero amount
            (0x60, &[0x00][..]),                    // an empty commitment
            (0x10, &[0xfd, 0x05, 0x00][..]),        // an amount not in its shortest form
        ] {
            assert!(
                split_token(&token_script(bitfield, rest)).is_err(),
                "bitfield {bitfield:#04x} with {rest:02x?} was accepted"
            );
        }
        // The prefix alone, cut short.
        assert!(split_token(&[PREFIX_TOKEN, 1, 2]).is_err());
    }

    #[test]
    fn amounts_are_written_with_eight_decimals_and_read_back_exactly() {
        for sats in [0, 1, 546, 99_999_999, 100_000_000, 2_099_999_997_690_000] {
            assert_eq!(
                crate::fee::bch_value_to_sats(&bch_json(sats)).unwrap(),
                sats
            );
        }
    }

    #[test]
    fn display_hashes_round_trip() {
        let hash: [u8; 32] = core::array::from_fn(|i| i as u8);
        assert_eq!(hash_from_display(&display_hex(&hash)).unwrap(), hash);
        assert!(hash_from_display("00").is_err());
    }
}
