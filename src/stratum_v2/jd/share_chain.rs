//! The coinbase tag of a share chain (BCH P2Pool v2) in the jobs this client
//! declares.
//!
//! A pool that runs a share chain names it in the coinbase of every job it
//! builds: one data push of lines split by 0x0F, `P2Poolv2`, an operator
//! line, a node line and a chain line. Explorers read it to tell the blocks
//! of the chain from others. A job declared there carries the same tag, with
//! the operator and node lines of this server and the chain line of the
//! pool, copied from its job and never computed here.
//!
//! The rules are the ones P2Pool runs, from its own crate
//! (`p2poolv2_coinbase_tag`): the node line is the node software and version
//! from the subversion of the node, at most 23 characters; the operator line
//! is the pool name, cut to what the node line and the chain line leave of
//! 64 bytes, so it is the last line cut. A name is trimmed, cut to fit or
//! replaced by `Unknown`, never refused. The crate tests the rules against
//! the examples P2Pool and Knuth test against, and so does this module.

use p2poolv2_coinbase_tag::{coinbase_tag, fit_coinbase_lines, TagName, TagNames};

/// The chain line in the coinbase of a pool job, split around its whole
/// extranonce: the one of its first data push that is a tag. `None` for a
/// job without one and for a coinbase that cannot be read.
pub use p2poolv2_coinbase_tag::job_chain_line as chain_line;

/// The operator or node line when no name the rules take is given.
pub use p2poolv2_coinbase_tag::UNKNOWN_OPERATOR as UNKNOWN;

/// The longest coinbase scriptSig BCH takes.
const MAX_SCRIPT: usize = 100;
/// The longest BIP34 height push (a height under 2^31).
const MAX_HEIGHT_PUSH: usize = 5;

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

/// The lines from the pool name `--pool-tag` and the BIP 14 `subversion` of
/// the node, such as `/Bitcoin Cash Node:29.2.1(EB32.0)/`, fitted as P2Pool
/// fits its own, and what was done to the pool name, for a warning at start.
/// The node line comes first and the operator line takes the room it leaves
/// beside a chain line, whose length is the same on every share chain.
pub fn lines(pool_name: Option<&str>, subversion: Option<&str>) -> (Lines, Option<String>) {
    let fitted = fit_coinbase_lines(TagNames {
        operator: pool_name,
        subversion,
        node_label: None,
    });
    let change = fitted
        .changes
        .into_iter()
        .find(|change| change.name == TagName::Operator)
        .map(|change| change.change);
    (
        Lines {
            operator: fitted.operator,
            node: fitted.node,
        },
        change,
    )
}

/// The tag with `lines` and the `chain` line of the pool, as one data push:
/// its length, then `P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>`.
pub fn tag_push(lines: &Lines, chain: &str) -> Vec<u8> {
    let tag = coinbase_tag(&lines.operator, &lines.node, chain.as_bytes());
    let mut push = vec![tag.len() as u8];
    push.extend(tag);
    push
}

/// Whether a tag push fits a coinbase scriptSig beside the height push and
/// an extranonce of `extranonce` bytes.
pub fn fits(push: &[u8], extranonce: usize) -> bool {
    MAX_HEIGHT_PUSH + push.len() + extranonce <= MAX_SCRIPT
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2poolv2_coinbase_tag::examples::{escape, examples};
    use p2poolv2_coinbase_tag::MAX_COINBASE_TAG_BYTES;

    /// A coinbase prefix and suffix whose scriptSig is `head`, an
    /// extranonce of `extranonce` bytes and `tail`, as the job of a pool
    /// splits it.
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

    // What: for every tag example of P2Pool without a node label, the pool
    // name and the subversion of the node give the exact tag the example
    // names, in one push.
    // Why: P2Pool, Knuth and this client test against the same examples, so
    // a declared job carries the tag the pool would write for the same names.
    // Look here if: the tag of a declared job differs from the one the pool
    // writes.
    #[test]
    fn the_tag_is_the_one_p2pool_writes_for_the_same_names() {
        let examples = examples().unwrap();
        let mut checked = 0;
        for example in examples
            .tags
            .iter()
            .filter(|example| example.node_label.is_none())
        {
            let (lines, _) = lines(example.operator.as_deref(), example.subversion.as_deref());
            let chain = std::str::from_utf8(&example.chain).unwrap();
            let push = tag_push(&lines, chain);
            assert_eq!(push[0] as usize, push.len() - 1, "{}", example.case);
            assert_eq!(escape(&push[1..]), escape(&example.tag), "{}", example.case);
            checked += 1;
        }
        assert!(checked >= 25, "{checked}");
    }

    // What: every job example of P2Pool reads its chain line, or none.
    // Why: the declared job copies the chain line of the pool from its job,
    // and a pool whose job names no share chain gets no share-chain tag.
    // Look here if: a declared job names no share chain, or the wrong one.
    #[test]
    fn the_chain_line_is_read_from_a_pool_job() {
        let examples = examples().unwrap();
        assert!(examples.jobs.len() >= 15);
        for example in &examples.jobs {
            assert_eq!(
                chain_line(&example.prefix, &example.suffix, example.extranonce),
                example.chain,
                "{}",
                example.case
            );
        }
    }

    // What: the pool name is trimmed, slashes at its ends dropped, cut to
    // what the node line leaves or `Unknown`, with what was done for a
    // warning; a name written as given says nothing.
    // Why: a name never stops the server, and the operator line is the last
    // line cut.
    // Look here if: the operator line of a declared job is not the one set.
    #[test]
    fn the_pool_name_is_cut_to_fit_or_unknown() {
        let bchn = Some("/Bitcoin Cash Node:29.2.1(EB32.0)/");
        assert_eq!(
            lines(Some("  /MyPool/  "), bchn),
            (
                Lines {
                    operator: "MyPool".into(),
                    node: "BCHN 29.2.1".into()
                },
                None
            )
        );
        let (long, change) = lines(
            Some("The Cyber Ashven Test Pool on Chipnet Number Two"),
            bchn,
        );
        assert_eq!(long.operator, "The Cyber Ashven Test Pool on Chipne");
        assert!(change.unwrap().contains("is cut to"));
        for unknown in [None, Some(""), Some("P2Poolv2")] {
            assert_eq!(lines(unknown, None), (Lines::default(), None));
        }
        let (left_out, change) = lines(Some("pool@example.com"), bchn);
        assert_eq!(left_out.operator, UNKNOWN);
        assert!(change.unwrap().contains("left out"));
    }

    // What: the longest tag fills 64 bytes in one push, fits a scriptSig
    // beside a 12-byte extranonce but not a 32-byte one, and reads back from
    // a job.
    // Why: the declared job carries the tag right after the height, before
    // the extranonce.
    // Look here if: a declared job leaves the share-chain tag out.
    #[test]
    fn the_longest_tag_is_one_push_that_fits_and_reads_back() {
        let (lines, _) = lines(
            Some("The Cyber Ashven Test Pool on Chipnet Number Two"),
            Some("/Bitcoin Cash Node:129.20.10(EB32.0)/"),
        );
        let longest = tag_push(&lines, "7k2m9q");
        assert_eq!(longest.len(), 1 + MAX_COINBASE_TAG_BYTES);
        assert!(fits(&longest, 12));
        assert!(!fits(&longest, 32));
        let mut head = vec![3, 0x15, 0xf9, 0x04];
        head.extend(&longest);
        let (prefix, suffix) = job(&head, 12, &[]);
        assert_eq!(chain_line(&prefix, &suffix, 12).as_deref(), Some("7k2m9q"));
    }
}
