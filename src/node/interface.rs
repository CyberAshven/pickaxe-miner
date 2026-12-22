//! The interfaces a node offers Pickaxe
//! What: a node URL names one interface by its scheme: `http://` and
//! `https://` are JSON-RPC (BCHN, Knuth, bchd), `grpc://` and `grpcs://`
//! gRPC (bchd's `bchrpc` or Knuth's `NodeService`, found on the first
//! call), and `capnp://` Knuth's Cap'n Proto. `METHODS` is the source of
//! truth for what each one answers: every call Pickaxe makes is a JSON-RPC
//! method, and each other interface answers it in the same JSON or says it
//! does not offer it. docs/node-requirements.md shows the same table, and a
//! test keeps the two equal.
//! Why: Knuth builds one RPC interface per binary (JSON-RPC, gRPC or Cap'n
//! Proto) and bchd adds gRPC to its JSON-RPC; one table keeps what Pickaxe
//! asks of a node in one place, as Knuth's own method table does for its
//! JSON-RPC and C API.
//! Look here if: a node over gRPC or Cap'n Proto fails a call, or the table
//! in the docs differs from what Pickaxe does.

/// An interface a node URL names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interface {
    JsonRpc,
    Grpc,
    CapnProto,
}

impl Interface {
    /// The interface `url`'s scheme names, if Pickaxe speaks it.
    pub fn of_url(url: &str) -> Option<Self> {
        let scheme = url.split_once("://")?.0.to_ascii_lowercase();
        match scheme.as_str() {
            "http" | "https" => Some(Self::JsonRpc),
            "grpc" | "grpcs" => Some(Self::Grpc),
            "capnp" => Some(Self::CapnProto),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::JsonRpc => "JSON-RPC",
            Self::Grpc => "gRPC",
            Self::CapnProto => "Cap'n Proto",
        }
    }
}

/// Whose gRPC service answers at a `grpc://` or `grpcs://` URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrpcService {
    /// bchd's `pb.bchrpc`.
    Bchd,
    /// Knuth's `kth.rpc.v1.NodeService`.
    Knuth,
}

/// One JSON-RPC method Pickaxe calls, and how the other interfaces answer
/// it: `None` where they do not.
pub struct Method {
    pub name: &'static str,
    pub bchd_grpc: Option<&'static str>,
    pub knuth_grpc: Option<&'static str>,
    pub knuth_capnp: Option<&'static str>,
}

impl Method {
    fn on(&self, interface: Interface, service: Option<GrpcService>) -> Option<&'static str> {
        match (interface, service) {
            (Interface::JsonRpc, _) => Some(self.name),
            (Interface::Grpc, Some(GrpcService::Bchd)) => self.bchd_grpc,
            (Interface::Grpc, Some(GrpcService::Knuth)) => self.knuth_grpc,
            (Interface::Grpc, None) => self.bchd_grpc.or(self.knuth_grpc),
            (Interface::CapnProto, _) => self.knuth_capnp,
        }
    }
}

/// Heights Knuth's typed `getblockhash` walk covers back from the tip.
pub const KNUTH_MAX_WALK: u64 = 16;

const BY_HASH_KNUTH: &str =
    "the network's fork block by its hash; other heights walk back from the tip, at most 16 blocks";
const MEMPOOL_ONLY_KNUTH: &str =
    "a mempool transaction by its txid; a confirmed one from the block \
     the caller names (Knuth keeps no transaction index, k-nuth/kth#904)";

/// Every method Pickaxe calls, in the order the docs list them.
pub const METHODS: &[Method] = &[
    Method {
        name: "getblockchaininfo",
        bchd_grpc: Some("`GetBlockchainInfo`; syncing while the tip is over a day old"),
        knuth_grpc: Some("`GetChainInfo`"),
        knuth_capnp: Some("`getChainInfo`; the network by its fork block"),
    },
    Method {
        name: "getblockcount",
        bchd_grpc: Some("`GetBlockchainInfo`"),
        knuth_grpc: Some("`GetChainInfo`"),
        knuth_capnp: Some("`getChainInfo`"),
    },
    Method {
        name: "getbestblockhash",
        bchd_grpc: Some("`GetBlockchainInfo`"),
        knuth_grpc: Some("`GetChainInfo`"),
        knuth_capnp: Some("`getChainInfo`"),
    },
    Method {
        name: "getblockhash",
        bchd_grpc: Some("`GetBlockInfo` by height"),
        knuth_grpc: Some(BY_HASH_KNUTH),
        knuth_capnp: Some(BY_HASH_KNUTH),
    },
    Method {
        name: "getblockheader",
        bchd_grpc: Some("`GetBlockInfo` by hash"),
        knuth_grpc: Some("`GetBlock`, its header"),
        knuth_capnp: Some("`getBlock`, its header"),
    },
    Method {
        name: "getblock",
        bchd_grpc: Some("`GetRawBlock`, decoded by Pickaxe"),
        knuth_grpc: Some("`GetBlock`, decoded by Pickaxe"),
        knuth_capnp: Some("`getBlock`, decoded by Pickaxe"),
    },
    Method {
        name: "getrawtransaction",
        bchd_grpc: Some("`GetRawTransaction`"),
        knuth_grpc: Some(MEMPOOL_ONLY_KNUTH),
        knuth_capnp: Some(MEMPOOL_ONLY_KNUTH),
    },
    Method {
        name: "gettxout",
        bchd_grpc: Some("`GetUnspentOutput`"),
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "getrawmempool",
        bchd_grpc: Some(
            "`GetMempool` with its transactions, linked by Pickaxe (bchd v0.22.2 omits arrival times)",
        ),
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "getmempoolinfo",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "sendrawtransaction",
        bchd_grpc: Some("`SubmitTransaction`"),
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "getnetworkinfo",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "testmempoolaccept",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "scantxoutset",
        bchd_grpc: Some("`ScanTxOutSet`"),
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "getblocktemplate",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "getblocktemplatelight",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "submitblock",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "submitblocklight",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
    Method {
        name: "validateblocktemplate",
        bchd_grpc: None,
        knuth_grpc: None,
        knuth_capnp: None,
    },
];

/// Marks an error as "this interface does not answer that method", so a
/// bchd gRPC URL can hand the call to its node's JSON-RPC.
const NOT_OFFERED_MARK: &str = " is not offered over ";

/// The error for `method` on an interface that does not answer it, naming
/// what does.
pub fn not_offered(method: &str, interface: &str) -> String {
    format!("{method}{NOT_OFFERED_MARK}{interface}: it needs the node's JSON-RPC")
}

// Calls a node does not have yet
// What: a gRPC or Cap'n Proto node that answers "unimplemented" for a call
// (it is older than this Pickaxe) is taken as not offering it, so the call
// fails as any not-offered call does and a URL with `#rpc=` sends it to the
// node's JSON-RPC.
// Why: Knuth is bringing every JSON-RPC method to its gRPC and Cap'n Proto
// (k-nuth/kth#890); a Pickaxe that has learned a new call must still work
// with a Knuth that has not.
// Look here if: a newer call fails against an older node instead of falling
// back.
/// The text the gRPC and Cap'n Proto modules give a call the node does not
/// have.
pub(crate) const UNIMPLEMENTED: &str = "the node does not have this call";

/// `error` from `method`, with a call the node does not have turned into
/// `not_offered`.
pub(crate) fn unimplemented_is_not_offered(error: String, method: &str, interface: &str) -> String {
    if error.ends_with(UNIMPLEMENTED) {
        not_offered(method, interface)
    } else {
        error
    }
}

/// Whether `error` says an interface does not answer the method.
pub fn is_not_offered(error: &str) -> bool {
    error.contains(NOT_OFFERED_MARK)
}

/// How `interface` (and `service`, for gRPC) answers `method`, if it does.
pub fn how(
    method: &str,
    interface: Interface,
    service: Option<GrpcService>,
) -> Option<&'static str> {
    METHODS
        .iter()
        .find(|row| row.name == method)
        .and_then(|row| row.on(interface, service))
}

/// The table in docs/node-requirements.md, as Markdown.
pub fn markdown_table() -> String {
    let cell = |how: Option<&str>| how.unwrap_or("—").to_owned();
    let mut table = String::from(
        "| JSON-RPC method | bchd gRPC | Knuth gRPC | Knuth Cap'n Proto |\n|---|---|---|---|\n",
    );
    for row in METHODS {
        table.push_str(&format!(
            "| `{}` | {} | {} | {} |\n",
            row.name,
            cell(row.bchd_grpc),
            cell(row.knuth_grpc),
            cell(row.knuth_capnp)
        ));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes_name_their_interfaces() {
        assert_eq!(Interface::of_url("http://h:8332"), Some(Interface::JsonRpc));
        assert_eq!(
            Interface::of_url("HTTPS://h:8334"),
            Some(Interface::JsonRpc)
        );
        assert_eq!(Interface::of_url("grpc://h:8332"), Some(Interface::Grpc));
        assert_eq!(Interface::of_url("grpcs://h:8335"), Some(Interface::Grpc));
        assert_eq!(
            Interface::of_url("capnp://h:8332"),
            Some(Interface::CapnProto)
        );
        assert_eq!(Interface::of_url("tcp://h:50001"), None);
        assert_eq!(Interface::of_url("h:8332"), None);
        // Every scheme the settings take is one Pickaxe speaks.
        for scheme in crate::config::NODE_URL_SCHEMES {
            assert!(
                Interface::of_url(&format!("{scheme}h")).is_some(),
                "{scheme}"
            );
        }
    }

    // What: every method Pickaxe sends a node is in `METHODS`.
    // Why: a call missing from the table would fail on gRPC and Cap'n Proto
    // without the docs saying so.
    // Look here if: this fails after a new node call was added.
    #[test]
    fn every_method_pickaxe_calls_is_in_the_table() {
        let sources = [
            include_str!("../node.rs"),
            include_str!("../electrum.rs"),
            include_str!("../electric/source/native.rs"),
            include_str!("../stratum_v2/provider.rs"),
            include_str!("../stratum_v2/command.rs"),
            include_str!("../stratum_v2/jd/server.rs"),
        ];
        let mut seen = 0;
        for source in sources {
            let calls = source
                .match_indices("rpc_call")
                .chain(source.match_indices(".call("));
            for (at, _) in calls {
                let rest = &source[at..];
                let Some(quote) = rest.find('"') else {
                    continue;
                };
                // The method is the first all-lowercase string after the
                // call's name, on the same or the next few lines (a URL
                // or a message is not one).
                if rest[..quote].matches('\n').count() > 3 {
                    continue;
                }
                let literal = rest[quote + 1..].split('"').next().unwrap_or_default();
                if literal.is_empty() || !literal.chars().all(|ch| ch.is_ascii_lowercase()) {
                    continue;
                }
                seen += 1;
                assert!(
                    METHODS.iter().any(|row| row.name == literal),
                    "{literal} is called but not in METHODS"
                );
            }
        }
        // The scan itself still finds the calls.
        assert!(seen > 30, "only {seen} node calls found");
    }

    #[test]
    fn a_call_the_node_does_not_have_is_not_offered() {
        let older = format!("Knuth gRPC: {UNIMPLEMENTED}");
        let error = unimplemented_is_not_offered(older, "sendrawtransaction", "Knuth gRPC");
        assert!(is_not_offered(&error), "{error}");
        assert!(error.starts_with("sendrawtransaction"), "{error}");
        let other = "Knuth gRPC: not found".to_string();
        assert_eq!(
            unimplemented_is_not_offered(other.clone(), "getblock", "Knuth gRPC"),
            other
        );
    }

    #[test]
    fn the_docs_show_the_table() {
        // A Windows checkout may turn the line ends into CRLF.
        let docs = include_str!("../../docs/node-requirements.md").replace("\r\n", "\n");
        assert!(
            docs.contains(&markdown_table()),
            "docs/node-requirements.md must hold node::interface::markdown_table():\n{}",
            markdown_table()
        );
    }

    #[test]
    fn mining_needs_json_rpc_on_every_other_interface() {
        for method in ["getblocktemplate", "submitblock", "validateblocktemplate"] {
            assert_eq!(how(method, Interface::JsonRpc, None), Some(method));
            for (interface, service) in [
                (Interface::Grpc, Some(GrpcService::Bchd)),
                (Interface::Grpc, Some(GrpcService::Knuth)),
                (Interface::CapnProto, None),
            ] {
                assert_eq!(how(method, interface, service), None);
            }
        }
        let error = not_offered("getblocktemplate", "Knuth gRPC");
        assert!(is_not_offered(&error));
        assert!(!is_not_offered("connect: refused"));
    }
}
