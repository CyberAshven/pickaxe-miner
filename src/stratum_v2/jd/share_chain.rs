//! The coinbase tag of a share chain (BCH P2Pool v2) in the jobs this client
//! declares.
//!
//! A pool that runs a share chain names it in the coinbase of every job it
//! builds: one data push of lines split by 0x0F, `P2Poolv2`, an operator
//! line, a node line and a chain line. Explorers read it to tell the blocks
//! of the chain from others. A job declared there carries the same tag, with
//! the operator and node lines of this server and the chain line of the
//! pool, copied from its job and never computed here. The lines follow the
//! name rules of the pool, so the pool reads them as it reads its own, and a name is cut to
//! fit or replaced by `Unknown`, never refused.

/// The first line of every tag.
pub const MARKER: &str = "P2Poolv2";
/// The byte between the lines.
pub const SEPARATOR: u8 = 0x0f;
/// The most characters of the operator line.
pub const MAX_OPERATOR: usize = 24;
/// The most characters of the node line.
pub const MAX_NODE: usize = 23;
/// The most bytes of a whole tag.
pub const MAX_TAG: usize = 64;
/// The most characters of the chain line: what the other lines leave.
pub const MAX_CHAIN: usize = MAX_TAG - MARKER.len() - 3 - MAX_OPERATOR - MAX_NODE;
/// The operator or node line when no name the rules take is given.
pub const UNKNOWN: &str = "Unknown";

/// A word this long made only of base58, hex or CashAddr characters may be
/// an address pasted without its prefix.
const ADDRESS_LIKE_WORD: usize = 20;
const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const CASHADDR: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// Version, the count of the one input, its null outpoint and the one-byte
/// length of a scriptSig of at most 100 bytes.
const SCRIPT_OFFSET: usize = 4 + 1 + 36 + 1;
/// The longest coinbase scriptSig BCH takes.
const MAX_SCRIPT: usize = 100;
/// The longest BIP34 height push (a height under 2^31).
const MAX_HEIGHT_PUSH: usize = 5;
/// The largest push whose length is its own opcode.
const MAX_DIRECT_PUSH: u8 = 0x4b;

/// The operator and node lines this server writes into the tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lines {
    pub operator: String,
    pub node: String,
}

impl Default for Lines {
    fn default() -> Self {
        Self {
            operator: UNKNOWN.into(),
            node: UNKNOWN.into(),
        }
    }
}

/// A line fitted from a configured name, and what was done to it, for a
/// warning at start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fitted {
    pub line: String,
    pub change: Option<String>,
}

/// Whether `name` may stand on a line of at most `max` characters: letters,
/// digits, spaces, `.`, `_` and `-` only, and no word of 20 or more base58,
/// hex or CashAddr characters, which may be an address. The pool applies the
/// same rules, so no address, email or URL goes into a block through a tag.
pub fn is_name(name: &str, max: usize) -> bool {
    name.len() <= max
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        && !name.split(' ').any(address_like)
}

fn address_like(word: &str) -> bool {
    word.len() >= ADDRESS_LIKE_WORD
        && (word.bytes().all(|byte| BASE58.contains(&byte))
            || word.bytes().all(|byte| byte.is_ascii_hexdigit())
            || word
                .bytes()
                .all(|byte| CASHADDR.contains(&byte.to_ascii_lowercase())))
}

/// The first `chars` characters of `text`.
fn cut(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// The operator line `--pool-tag` gives: spaces at its ends dropped and cut
/// to 24 characters; `Unknown` when nothing is left, for `P2Poolv2`, and for
/// a name the rules leave out (cutting cannot fix it), as the pool fits its
/// own `pool_signature`.
pub fn operator_line(name: &str) -> Fitted {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == MARKER {
        return Fitted {
            line: UNKNOWN.into(),
            change: None,
        };
    }
    let line = cut(trimmed, MAX_OPERATOR).trim_end();
    if !is_name(line, MAX_OPERATOR) {
        return Fitted {
            line: UNKNOWN.into(),
            change: Some(format!(
                "{trimmed:?} has a character other than letters, digits, spaces, '.', '_' and \
                 '-', or a word that may be an address: the operator line of a share chain is \
                 {UNKNOWN}"
            )),
        };
    }
    Fitted {
        line: line.into(),
        change: (line != trimmed).then(|| {
            format!("{trimmed:?} is cut to {line:?}, the {MAX_OPERATOR} characters of the operator line of a share chain")
        }),
    }
}

/// The node line from the client and version of the node, such as "Bitcoin Cash
/// Node 29.2.1", as the pool fills its own: a longer one keeps the version
/// whole and cuts the name; the name alone when the version breaks the rules;
/// `Unknown` without a client the rules take.
pub fn node_line(client: Option<&str>) -> String {
    let client = client.map(str::trim).unwrap_or_default();
    let (software, version) = match client.rsplit_once(' ') {
        Some((name, version)) if version.starts_with(|c: char| c.is_ascii_digit()) => {
            (name.trim_end(), version)
        }
        _ => (client, ""),
    };
    let mut line = match (software.is_empty(), version.is_empty()) {
        (false, false) => format!("{software} {version}"),
        _ => client.to_owned(),
    };
    if line.chars().count() > MAX_NODE {
        let room = MAX_NODE.saturating_sub(version.chars().count() + 1);
        let name = cut(software, room).trim_end();
        line = if !version.is_empty() && !name.is_empty() {
            format!("{name} {version}")
        } else {
            cut(&line, MAX_NODE).trim_end().to_owned()
        };
    }
    if !line.is_empty() && is_name(&line, MAX_NODE) {
        line
    } else if !software.is_empty() && is_name(software, MAX_NODE) {
        software.to_owned()
    } else {
        UNKNOWN.into()
    }
}

/// The tag with `lines` and the `chain` line of the pool, as one data push: its
/// length, then `P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>`. A line
/// that breaks the rules is written empty, so the rest still counts.
pub fn tag_push(lines: &Lines, chain: &str) -> Vec<u8> {
    let operator = Some(lines.operator.as_str()).filter(|line| is_name(line, MAX_OPERATOR));
    let node = Some(lines.node.as_str()).filter(|line| is_name(line, MAX_NODE));
    let mut tag = MARKER.as_bytes().to_vec();
    for line in [
        operator.unwrap_or_default(),
        node.unwrap_or_default(),
        chain,
    ] {
        tag.push(SEPARATOR);
        tag.extend_from_slice(line.as_bytes());
    }
    let mut push = vec![tag.len() as u8];
    push.extend(tag);
    push
}

/// Whether a tag push fits a coinbase scriptSig beside the height push and
/// an extranonce of `extranonce` bytes.
pub fn fits(push: &[u8], extranonce: usize) -> bool {
    MAX_HEIGHT_PUSH + push.len() + extranonce <= MAX_SCRIPT
}

/// The chain line in the coinbase of a pool job, split around its whole
/// extranonce of `extranonce` bytes: the first data push of its scriptSig
/// that is a tag with a chain line the rules take. `None` for a job without
/// one and for a coinbase that cannot be read.
pub fn chain_line(prefix: &[u8], suffix: &[u8], extranonce: usize) -> Option<String> {
    // A coinbase has one input; its scriptSig fits a one-byte length.
    if prefix.len() < SCRIPT_OFFSET || prefix[4] != 1 {
        return None;
    }
    let script_len = usize::from(prefix[SCRIPT_OFFSET - 1]);
    if script_len > MAX_SCRIPT {
        return None;
    }
    let before = prefix.len() - SCRIPT_OFFSET;
    let after = script_len.checked_sub(extranonce)?.checked_sub(before)?;
    // The scriptSig as a miner completes it. The extranonce bytes are zeros
    // here: a push that holds them keeps its size, and no tag is inside
    // them.
    let mut script = prefix[SCRIPT_OFFSET..].to_vec();
    script.resize(before + extranonce, 0);
    script.extend_from_slice(suffix.get(..after)?);
    let mut at = 0;
    let take = |at: &mut usize, bytes: usize| -> Option<usize> {
        let field = script.get(*at..at.checked_add(bytes)?)?;
        *at += bytes;
        Some(
            field
                .iter()
                .rev()
                .fold(0usize, |value, byte| value << 8 | usize::from(*byte)),
        )
    };
    while at < script.len() {
        let code = script[at];
        at += 1;
        let size = match code {
            1..=MAX_DIRECT_PUSH => usize::from(code),
            0x4c => take(&mut at, 1)?,
            0x4d => take(&mut at, 2)?,
            0x4e => take(&mut at, 4)?,
            // Any other operation carries no data.
            _ => continue,
        };
        // A push past the end ends the reading: nothing after it can be told
        // apart from its data.
        let data = script.get(at..at.checked_add(size)?)?;
        at += size;
        if let Some(chain) = chain_of(data) {
            return Some(chain);
        }
    }
    None
}

/// The chain line of `data` when it is a tag: the marker line, then the
/// operator, node and chain lines.
fn chain_of(data: &[u8]) -> Option<String> {
    let rest = data.strip_prefix(MARKER.as_bytes())?;
    if rest.first() != Some(&SEPARATOR) {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let chain = text.split(char::from(SEPARATOR)).nth(3)?;
    (!chain.is_empty() && is_name(chain, MAX_CHAIN)).then(|| chain.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A coinbase prefix and suffix whose scriptSig is `head`, an
    /// extranonce of `extranonce` bytes and `tail`, as the job of a pool splits
    /// it.
    fn job(head: &[u8], extranonce: usize, tail: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut prefix = 2u32.to_le_bytes().to_vec();
        prefix.push(1);
        prefix.extend([0; 32]);
        prefix.extend([0xff; 4]);
        prefix.push((head.len() + extranonce + tail.len()) as u8);
        prefix.extend(head);
        let mut suffix = tail.to_vec();
        suffix.extend(u32::MAX.to_le_bytes());
        suffix.extend([1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x51, 0, 0, 0, 0]);
        (prefix, suffix)
    }

    fn pool_tag(chain: &str) -> Vec<u8> {
        tag_push(
            &Lines {
                operator: "Some Pool".into(),
                node: "Bitcoin Cash Nod 29.2.1".into(),
            },
            chain,
        )
    }

    // What: the chain line is read from the tag push of a pool job,
    // before the extranonce and after it, through every push size opcode
    // and past pushes that hold no tag.
    // Why: the pool writes its tag where its coinbase layout puts it; the
    // declared job copies its chain line.
    // Look here if: a job declared to a P2Pool pool lacks the share-chain tag.
    #[test]
    fn the_chain_line_is_read_from_a_pool_job() {
        let height = [3, 0x15, 0xf9, 0x04];
        let mut head = height.to_vec();
        head.extend(pool_tag("7k2m9q"));
        let (prefix, suffix) = job(&head, 12, &[]);
        assert_eq!(chain_line(&prefix, &suffix, 12).as_deref(), Some("7k2m9q"));
        // After the extranonce, behind a push that holds no tag.
        let mut tail = vec![2, b'h', b'i'];
        tail.extend(pool_tag("abcdef"));
        let (prefix, suffix) = job(&height, 8, &tail);
        assert_eq!(chain_line(&prefix, &suffix, 8).as_deref(), Some("abcdef"));
        // Each push size opcode, and an operation with no data before it.
        let tag = &pool_tag("q9")[1..];
        for opcode in [0x4c, 0x4d, 0x4e] {
            let mut head = height.to_vec();
            head.push(0x00);
            head.push(opcode);
            let size = tag.len() as u32;
            head.extend(
                &size.to_le_bytes()[..match opcode {
                    0x4c => 1,
                    0x4d => 2,
                    _ => 4,
                }],
            );
            head.extend(tag);
            let (prefix, suffix) = job(&head, 4, &[]);
            assert_eq!(chain_line(&prefix, &suffix, 4).as_deref(), Some("q9"));
        }
    }

    // What: no chain for a job without a valid tag (no marker, the marker
    // in another case, too few lines, an empty, too long or broken chain
    // line), and nothing read from a coinbase that cannot be read (short
    // prefix, two inputs, a scriptSig past 100 bytes, an extranonce that
    // does not fit, a cut suffix, a push past the end).
    // Why: a pool without a share chain gets no share-chain tag; a bad job
    // never stops the client.
    // Look here if: a share-chain tag goes to a pool without a share chain.
    #[test]
    fn a_job_without_a_valid_tag_names_no_chain() {
        let height = [3, 0x15, 0xf9, 0x04];
        let pushed = |data: &[u8]| {
            let mut head = height.to_vec();
            head.push(data.len() as u8);
            head.extend(data);
            let (prefix, suffix) = job(&head, 8, &[]);
            chain_line(&prefix, &suffix, 8)
        };
        assert_eq!(pushed(b"/MyPool/"), None);
        assert_eq!(pushed(b"p2poolv2\x0fA\x0fB\x0fabc"), None);
        assert_eq!(pushed(b"P2Poolv2\x0fA\x0fB"), None);
        assert_eq!(pushed(b"P2Poolv2\x0fA\x0fB\x0f"), None);
        assert_eq!(pushed(b"P2Poolv2\x0fA\x0fB\x0fabcdefg"), None);
        assert_eq!(pushed(b"P2Poolv2\x0fA\x0fB\x0fab/c"), None);
        assert_eq!(pushed(b"P2Poolv2\x0fA\x0fB\x0fabc").as_deref(), Some("abc"));
        let mut head = height.to_vec();
        head.extend(pool_tag("abc"));
        let (prefix, suffix) = job(&head, 8, &[]);
        assert_eq!(chain_line(&prefix[..40], &suffix, 8), None);
        let mut two = prefix.clone();
        two[4] = 2;
        assert_eq!(chain_line(&two, &suffix, 8), None);
        let mut long = prefix.clone();
        long[41] = 101;
        assert_eq!(chain_line(&long, &suffix, 8), None);
        assert_eq!(chain_line(&prefix, &suffix, 90), None);
        let (prefix, suffix) = job(&height, 8, &pool_tag("abc"));
        assert_eq!(chain_line(&prefix, &suffix[..10], 8), None);
        let (prefix, suffix) = job(&[3, 0x15, 0xf9, 0x04, 0x4b, 1, 2], 8, &[]);
        assert_eq!(chain_line(&prefix, &suffix, 8), None);
    }

    // What: the operator line is `--pool-tag` trimmed and cut to 24
    // characters; `Unknown` when nothing is left, for `P2Poolv2` and for a
    // name the rules leave out, with what was done for a warning.
    // Why: the operator line of the pool follows the same rules; a name never
    // stops the server.
    // Look here if: the operator line of a declared job differs from the one
    // the pool writes.
    #[test]
    fn the_operator_line_is_cut_to_fit_or_unknown() {
        let fitted = |name: &str| operator_line(name);
        assert_eq!(
            fitted("  MyPool  "),
            Fitted {
                line: "MyPool".into(),
                change: None
            }
        );
        let long = fitted("A Pool Name Longer Than 24 Characters");
        assert_eq!(long.line, "A Pool Name Longer Than");
        assert!(long.change.unwrap().contains("is cut to"));
        for unknown in ["", "   ", "P2Poolv2"] {
            assert_eq!(fitted(unknown), Fitted::default_unknown());
        }
        for left_out in ["/MyPool/", "pool@example.com", "qqs3e5fwjq7nq9c2ym4w6z3y"] {
            let fitted = fitted(left_out);
            assert_eq!(fitted.line, UNKNOWN);
            assert!(fitted
                .change
                .unwrap()
                .contains("the operator line of a share chain is Unknown"));
        }
    }

    impl Fitted {
        fn default_unknown() -> Self {
            Self {
                line: UNKNOWN.into(),
                change: None,
            }
        }
    }

    // What: the node line is the client and version of the node; a longer one
    // keeps the version whole and cuts the name; the name alone for a
    // version the rules leave out; `Unknown` with no client or one the rules
    // leave out.
    // Why: the pool fills its own node line the same way, so neither line
    // is ever empty.
    // Look here if: the node line of a declared job is empty or names no node.
    #[test]
    fn the_node_line_is_filled_from_the_node() {
        for (client, line) in [
            (Some("Knuth 0.81.0"), "Knuth 0.81.0"),
            (Some("Bitcoin Cash Node 29.2.1"), "Bitcoin Cash Nod 29.2.1"),
            (
                Some("Knuth 1.7.0-nightly.2026-12-04"),
                "Knuth 1.7.0-nightly.202",
            ),
            (Some("Knuth 0.0.0-dev+abc"), "Knuth"),
            (Some("Kn/uth 1+2"), UNKNOWN),
            (Some(""), UNKNOWN),
            (None, UNKNOWN),
        ] {
            assert_eq!(node_line(client), line, "{client:?}");
            assert!(is_name(&node_line(client), MAX_NODE));
        }
    }

    // What: the written tag is one push of `P2Poolv2`, the operator, node
    // and chain lines split by 0x0F; a line that breaks the rules is written
    // empty; the longest lines fill 64 bytes, fit a scriptSig beside a
    // 12-byte extranonce and read back.
    // Why: the pool checks the tag of a declared job with these rules and
    // reads its chain line from it.
    // Look here if: the pool warns that it will not attribute the blocks of
    // a declared job.
    #[test]
    fn the_tag_is_one_push_that_reads_back() {
        let push = tag_push(
            &Lines {
                operator: "MyPool".into(),
                node: "Knuth 0.81.0".into(),
            },
            "7k2m9q",
        );
        assert_eq!(push[0] as usize, push.len() - 1);
        assert_eq!(&push[1..], b"P2Poolv2\x0fMyPool\x0fKnuth 0.81.0\x0f7k2m9q");
        let broken = tag_push(
            &Lines {
                operator: "/MyPool/".into(),
                node: "x".repeat(24),
            },
            "7k2m9q",
        );
        assert_eq!(&broken[1..], b"P2Poolv2\x0f\x0f\x0f7k2m9q");
        let longest = tag_push(
            &Lines {
                operator: "A Very Long Pool Name 24".into(),
                node: "Bitcoin Cash Nod 29.2.1".into(),
            },
            &"c".repeat(MAX_CHAIN),
        );
        assert_eq!(
            (MAX_OPERATOR, MAX_NODE, longest.len()),
            (24, 23, 1 + MAX_TAG)
        );
        assert!(fits(&longest, 12));
        assert!(!fits(&longest, 32));
        let mut head = vec![3, 0x15, 0xf9, 0x04];
        head.extend(&longest);
        let (prefix, suffix) = job(&head, 12, &[]);
        assert_eq!(
            chain_line(&prefix, &suffix, 12),
            Some("c".repeat(MAX_CHAIN))
        );
    }
}
