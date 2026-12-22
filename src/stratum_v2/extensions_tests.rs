//! Byte-level checks against Knuth's own vectors. Each `knuth` comment names
//! the test file and line at the extension's head in CyberAshven/kth:
//! worker-hashrate 3311cc2555, jd-payout-outputs 854d7100b8,
//! jd-large-templates 6370ee1e1c, tdp-large-templates 9ddf0d0b66.

use super::*;

/// Knuth's `marked_hash(first)`: bytes first, first + 1, ... in order
/// (src/node/test/sv2_jd_messages.cpp:19).
fn marked(first: u8) -> Hash {
    std::array::from_fn(|index| first.wrapping_add(index as u8))
}

/// Encodes, decodes back to the same message and bytes, and refuses every
/// shorter buffer and one trailing byte, as Knuth's `require_codec` does.
fn round_trip<M: ExtensionMessage + PartialEq + std::fmt::Debug>(message: &M) -> Vec<u8> {
    let bytes = message.encode().unwrap();
    assert_eq!(M::decode(&bytes).as_ref(), Some(message));
    for cut in 0..bytes.len() {
        assert!(
            M::decode(&bytes[..cut]).is_none(),
            "{cut} of {}",
            bytes.len()
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(M::decode(&trailing).is_none());
    bytes
}

/// The frame's header: the type (channel bit clear), the message type and
/// the U24 length, then the payload.
fn framed<M: ExtensionMessage>(message: &M) -> Vec<u8> {
    message.frame().unwrap().as_bytes().to_vec()
}

// What: RequestExtensions and its answers encode as Knuth's vectors (a U16
// request id, SEQ0_64K[U16] lists) and frame with extension 0x0001, message
// types 0, 1 and 2 and the channel bit clear; a list over 65,535 items is
// refused.
// Look here if: the negotiation's codec changes.
#[test]
fn negotiation_messages_match_knuths_bytes() {
    // knuth: src/node/test/sv2_extensions.cpp:56 (worker-hashrate head).
    let ask = RequestExtensions {
        request_id: 1,
        requested: vec![WORKER_HASHRATE],
    };
    assert_eq!(round_trip(&ask), [0x01, 0x00, 0x01, 0x00, 0x02, 0x00]);
    // knuth: src/node/test/sv2_jd_messages.cpp:286 (jd-payout-outputs head).
    let payout = RequestExtensions {
        request_id: 1,
        requested: vec![PAYOUT_OUTPUTS],
    };
    assert_eq!(round_trip(&payout), [0x01, 0x00, 0x01, 0x00, 0x52, 0x50]);
    assert_eq!(
        framed(&payout),
        [0x01, 0x00, 0x00, 0x06, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x52, 0x50]
    );
    round_trip(&RequestExtensions::default());
    let granted = RequestExtensionsSuccess {
        request_id: 7,
        supported: vec![0x0002, 0x0003],
    };
    assert_eq!(
        round_trip(&granted),
        [0x07, 0x00, 0x02, 0x00, 0x02, 0x00, 0x03, 0x00]
    );
    assert_eq!(framed(&granted)[..3], [0x01, 0x00, 0x01]);
    let refused = RequestExtensionsError {
        request_id: 4,
        unsupported: vec![0x0002],
        required: vec![0x00ab],
    };
    assert_eq!(
        round_trip(&refused),
        [0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x01, 0x00, 0xab, 0x00]
    );
    assert_eq!(framed(&refused)[..3], [0x01, 0x00, 0x02]);
    let over = RequestExtensions {
        request_id: 1,
        requested: vec![0; SEQ_MAX + 1],
    };
    assert!(over.encode().is_err());
    let full = RequestExtensions {
        request_id: 1,
        requested: vec![PAYOUT_OUTPUTS; SEQ_MAX],
    };
    assert_eq!(
        RequestExtensions::decode(&full.encode().unwrap()),
        Some(full)
    );
}

// What: the server's answer grants the supported extensions in the order
// asked, once each; asking for none it supports, or for nothing, is answered
// with Error naming them and requiring none (Knuth's mining_session
// negotiate).
// Look here if: `negotiation_answer` changes.
#[test]
fn the_answer_grants_what_is_supported_or_refuses_all() {
    let ask = |requested: Vec<u16>| RequestExtensions {
        request_id: 5,
        requested,
    };
    let supported = |extension: u16| matches!(extension, 0x4D4D | WORKER_HASHRATE);
    let mut frame =
        negotiation_answer(&ask(vec![0x0003, 0x0002, 0x4D4D, 0x0002]), supported).unwrap();
    assert_eq!(frame.header().msg_type(), REQUEST_EXTENSIONS_SUCCESS);
    assert_eq!(
        RequestExtensionsSuccess::decode(frame.payload()),
        Some(RequestExtensionsSuccess {
            request_id: 5,
            supported: vec![0x0002, 0x4D4D],
        })
    );
    for requested in [vec![0x0003], vec![]] {
        let mut frame = negotiation_answer(&ask(requested.clone()), supported).unwrap();
        assert_eq!(frame.header().msg_type(), REQUEST_EXTENSIONS_ERROR);
        assert_eq!(
            RequestExtensionsError::decode(frame.payload()),
            Some(RequestExtensionsError {
                request_id: 5,
                unsupported: requested,
                required: Vec::new(),
            })
        );
    }
}

// What: the worker TLV is U16 type, U8 field and U16 length little-endian
// then the name (Knuth's Worker_001 and rig-7 vectors); fields follow each
// other to the end; a header or value cut short is malformed; a name is cut
// to 32 bytes between characters.
// Look here if: `Tlv` changes.
#[test]
fn worker_fields_match_knuths_bytes() {
    // knuth: src/node/test/sv2_extensions.cpp:79 (worker-hashrate head).
    let worker = Tlv::user_identity("Worker_001");
    let mut expected = vec![0x02, 0x00, 0x01, 0x0a, 0x00];
    expected.extend_from_slice(b"Worker_001");
    assert_eq!(worker.encode().unwrap(), expected);
    // knuth: src/node/test/sv2_extensions.cpp:90.
    assert_eq!(
        Tlv::user_identity("").encode().unwrap(),
        [0x02, 0x00, 0x01, 0x00, 0x00]
    );
    // knuth: src/node/test/sv2_mining_session.cpp:788.
    let rig = [0x02, 0x00, 0x01, 0x05, 0x00, b'r', b'i', b'g', b'-', b'7'];
    assert_eq!(Tlv::user_identity("rig-7").encode().unwrap(), rig);
    let mut two = Tlv {
        extension: 0x0003,
        field: 0x07,
        value: vec![0xaa],
    }
    .encode()
    .unwrap();
    two.extend_from_slice(&expected);
    let fields = Tlv::read_all(&two).unwrap();
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].value, [0xaa]);
    assert_eq!(fields[1], worker);
    assert_eq!(Tlv::read_all(&[]), Some(Vec::new()));
    for cut in 1..expected.len() {
        assert!(Tlv::read_all(&expected[..cut]).is_none(), "{cut}");
    }
    // knuth: src/node/test/sv2_extensions.cpp:120-127, the 32-byte cut.
    let exact = "w".repeat(32);
    assert_eq!(
        Tlv::user_identity(&format!("{exact}x")).value,
        exact.as_bytes()
    );
    // A STR0_255-like name is printable ASCII (sv2-spec PR #252): other
    // characters are left out before the cut, and 0x20 and 0x7E stay.
    let straddling = format!("{}é", "w".repeat(31));
    assert_eq!(
        Tlv::user_identity(&straddling).value,
        "w".repeat(31).as_bytes()
    );
    let accented = format!("{}é", "w".repeat(30));
    assert_eq!(
        Tlv::user_identity(&accented).value,
        "w".repeat(30).as_bytes()
    );
    assert_eq!(Tlv::user_identity("a\u{1f}b\u{7f}c d~").value, b"abc d~");
}

// What: what a share's trailing bytes name: without the grant whole fields
// are ignored; with it the first user_identity names the worker, other
// fields (another extension's, or 0x0002's field 2) are ignored, and one
// over 32 bytes is `user-identity-too-long`; bytes that are not whole fields
// are malformed either way (Knuth's stray byte, short header and long
// length).
// Look here if: `share_worker` changes.
#[test]
fn a_share_names_its_worker_only_once_granted() {
    let fields = |list: &[Tlv]| -> Vec<u8> {
        list.iter()
            .flat_map(|field| field.encode().unwrap())
            .collect()
    };
    let named = fields(&[
        Tlv {
            extension: 0x0003,
            field: 0x01,
            value: vec![1, 2],
        },
        Tlv::user_identity("rig-7"),
        Tlv {
            extension: WORKER_HASHRATE,
            field: 0x02,
            value: vec![9],
        },
        Tlv::user_identity("second"),
    ]);
    assert_eq!(share_worker(&named, true), Ok(Some("rig-7".into())));
    assert_eq!(share_worker(&named, false), Ok(None));
    assert_eq!(share_worker(&[], true), Ok(None));
    let long = fields(&[Tlv {
        extension: WORKER_HASHRATE,
        field: USER_IDENTITY_FIELD,
        value: vec![b'w'; 33],
    }]);
    assert_eq!(share_worker(&long, true), Err(Some(USER_IDENTITY_TOO_LONG)));
    assert_eq!(share_worker(&long, false), Ok(None));
    // knuth: src/node/test/sv2_mining_session.cpp:791-792.
    for malformed in [
        &[0x00][..],
        &[0x02, 0x00, 0x01],
        &[0x02, 0x00, 0x01, 0x05, 0x00, b'r', b'i'],
    ] {
        assert_eq!(share_worker(malformed, true), Err(None));
        assert_eq!(share_worker(malformed, false), Err(None));
    }
}

// What: Requested Payout Outputs' four messages encode field by field in
// order (the request's head, operator name and node subversion after the
// bits; Success's coinbase prefix after the outputs), frame with extension
// 0x5052 and types 0 to 3, and refuse a token, head, name or prefix over 255
// bytes, a name that is not UTF-8, and outputs over 65,535.
// Why: BCH P2Pool reads these exact bytes; the request and Success follow
// its layout, the Error and the notice Knuth's vectors.
// Look here if: the 0x5052 codec changes.
#[test]
fn payout_output_messages_match_their_layout() {
    let request = RequestPayoutOutputs {
        request_id: 0x0403_0201,
        token: vec![0xaa, 0xbb],
        available_payout_value: 0x0807_0605_0403_0201,
        height: 101,
        prev_hash: marked(1),
        nbits: 0x207f_ffff,
        coinbase_script_head: vec![0x01, 0x65],
        operator_name: "MyPool".into(),
        node_subversion: "/Knuth:1.9.0/".into(),
    };
    let mut expected = vec![0x01, 0x02, 0x03, 0x04, 0x02, 0xaa, 0xbb];
    expected.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
    expected.extend_from_slice(&[0x65, 0x00, 0x00, 0x00]);
    expected.extend((1..=0x20).collect::<Vec<u8>>());
    expected.extend_from_slice(&[0xff, 0xff, 0x7f, 0x20, 0x02, 0x01, 0x65]);
    expected.push(6);
    expected.extend_from_slice(b"MyPool");
    expected.push(13);
    expected.extend_from_slice(b"/Knuth:1.9.0/");
    assert_eq!(round_trip(&request), expected);
    assert_eq!(framed(&request)[..6], [0x52, 0x50, 0x00, 79, 0, 0]);
    // Empty names are two zero lengths.
    let unnamed = RequestPayoutOutputs {
        operator_name: String::new(),
        node_subversion: String::new(),
        ..request.clone()
    };
    assert_eq!(round_trip(&unnamed)[55..], [0x02, 0x01, 0x65, 0x00, 0x00]);
    let success = RequestPayoutOutputsSuccess {
        request_id: 7,
        flags: EXACT_OUTPUTS,
        version: 2,
        sequence: 0xffff_fffe,
        locktime: 100,
        outputs: vec![0x51],
        coinbase_prefix: vec![0x01, 0x65, 0x02, 0xaa, 0xbb],
    };
    assert_eq!(
        round_trip(&success),
        [
            0x07, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0xfe, 0xff,
            0xff, 0xff, 0x64, 0x00, 0x00, 0x00, 0x01, 0x00, 0x51, 0x05, 0x01, 0x65, 0x02, 0xaa,
            0xbb
        ]
    );
    assert_eq!(framed(&success)[..3], [0x52, 0x50, 0x01]);
    // A name that is not UTF-8 is a malformed request.
    let mut bad = expected.clone();
    let name = bad.len() - 14 - 6;
    bad[name] = 0xff;
    assert_eq!(RequestPayoutOutputs::decode(&bad), None);
    // knuth: src/node/test/sv2_jd_messages.cpp:364-366.
    let stale = RequestPayoutOutputsError {
        request_id: 7,
        code: STALE_PAYOUT_OUTPUTS.into(),
    };
    let mut expected = vec![0x07, 0x00, 0x00, 0x00, 20];
    expected.extend_from_slice(b"stale-payout-outputs");
    assert_eq!(round_trip(&stale), expected);
    assert_eq!(framed(&stale)[..3], [0x52, 0x50, 0x02]);
    // knuth: src/node/test/sv2_jd_messages.cpp:367-368: no payload.
    assert_eq!(
        framed(&PayoutOutputsStale),
        [0x52, 0x50, 0x03, 0x00, 0x00, 0x00]
    );
    assert_eq!(PayoutOutputsStale::decode(&[0]), None);
    // The largest fields pass; one byte more is refused.
    let largest = RequestPayoutOutputs {
        token: vec![0; 255],
        coinbase_script_head: vec![0; 255],
        operator_name: "o".repeat(255),
        node_subversion: "n".repeat(255),
        ..request.clone()
    };
    round_trip(&largest);
    for over in [
        RequestPayoutOutputs {
            token: vec![0; 256],
            ..request.clone()
        },
        RequestPayoutOutputs {
            coinbase_script_head: vec![0; 256],
            ..request.clone()
        },
        RequestPayoutOutputs {
            operator_name: "o".repeat(256),
            ..request.clone()
        },
        RequestPayoutOutputs {
            node_subversion: "n".repeat(256),
            ..request
        },
    ] {
        assert!(over.encode().is_err());
    }
    round_trip(&RequestPayoutOutputsSuccess {
        coinbase_prefix: vec![0; 255],
        ..success.clone()
    });
    assert!(RequestPayoutOutputsSuccess {
        coinbase_prefix: vec![0; 256],
        ..success.clone()
    }
    .encode()
    .is_err());
    // A STR0_255 cut keeps whole characters: 'é' is two bytes.
    let long = format!("{}é", "a".repeat(254));
    assert_eq!(str0_255(&long), "a".repeat(254));
    assert_eq!(str0_255("MyPool"), "MyPool");
    assert!(RequestPayoutOutputsSuccess {
        outputs: vec![0; SEQ_MAX + 1],
        ..success.clone()
    }
    .encode()
    .is_err());
    assert!(RequestPayoutOutputsSuccess {
        outputs: vec![0; SEQ_MAX],
        ..success
    }
    .encode()
    .is_ok());
    assert!(RequestPayoutOutputsError {
        request_id: 1,
        code: "e".repeat(256),
    }
    .encode()
    .is_err());
}

// What: 0x4C54's page and positions encode as Knuth's vectors (a U32 request
// id, SEQ0_64K of 32-byte ids or U32 positions, positions past U16 exact),
// frame with extension 0x4C54 and types 1 and 2, and refuse 65,536 items.
// Look here if: the 0x4C54 codec changes.
#[test]
fn large_template_messages_match_knuths_bytes() {
    // knuth: src/node/test/sv2_jd_messages.cpp:398-403 (jd-large-templates head).
    let page = DeclareMiningJobTransactions {
        request_id: 0x0403_0201,
        txids: vec![marked(1), marked(0x40)],
    };
    let bytes = round_trip(&page);
    assert_eq!(bytes.len(), 4 + 2 + 2 * 32);
    assert_eq!(bytes[..6], [0x01, 0x02, 0x03, 0x04, 0x02, 0x00]);
    assert_eq!(bytes[6..38], marked(1));
    assert_eq!(framed(&page)[..3], [0x54, 0x4c, 0x01]);
    round_trip(&DeclareMiningJobTransactions::default());
    assert!(DeclareMiningJobTransactions {
        request_id: 1,
        txids: vec![[0; 32]; SEQ_MAX + 1],
    }
    .encode()
    .is_err());
    // knuth: src/node/test/sv2_jd_messages.cpp:410-412.
    let ask = ProvideMissingTransactionsPositions {
        request_id: 7,
        positions: vec![0x0001_0000, 3],
    };
    assert_eq!(
        round_trip(&ask),
        [0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00]
    );
    assert_eq!(framed(&ask)[..3], [0x54, 0x4c, 0x02]);
    assert!(ProvideMissingTransactionsPositions {
        request_id: 1,
        positions: vec![0; SEQ_MAX + 1],
    }
    .encode()
    .is_err());
}

// What: paging leaves a list of up to 65,535 ids whole; past that, full
// pages of 65,535 go first and DeclareMiningJob carries the last 1 to
// 65,535, as Knuth's declare_work splits them (jd_declaration.cpp:352-368 at
// the jd-large-templates head).
// Look here if: `pages` changes.
#[test]
fn paging_splits_as_knuth_does() {
    let ids = |count: usize| -> Vec<Hash> {
        (0..count)
            .map(|index| {
                let mut id = [0; 32];
                id[..8].copy_from_slice(&(index as u64).to_le_bytes());
                id
            })
            .collect()
    };
    for (count, paged, last) in [
        (0, 0, 0),
        (1, 0, 1),
        (SEQ_MAX, 0, SEQ_MAX),
        (SEQ_MAX + 1, 1, 1),
        (2 * SEQ_MAX, 1, SEQ_MAX),
        (2 * SEQ_MAX + 1, 2, 1),
    ] {
        let all = ids(count);
        let (pages, tail) = pages(&all);
        assert_eq!((pages.len(), tail.len()), (paged, last), "{count}");
        assert!(pages.iter().all(|page| page.len() == SEQ_MAX));
        let joined: Vec<Hash> = pages.concat().into_iter().chain(tail.to_vec()).collect();
        assert_eq!(joined, all);
    }
}

// What: 0x4C54's Template Distribution messages encode as Knuth's vectors:
// RequestTransactionData.Transactions is a U64 template id then
// SEQ0_64K[B0_16M] (U24 lengths), Kept a U64 template id, a U64 base
// template id then the B0_16M bitmap as given; both frame with extension
// 0x4C54, types 3 and 4 and the channel bit clear. Each fills at most one
// frame: one of exactly 16,777,215 payload bytes passes and one byte more
// is refused either way, and 65,536 transactions are refused.
// Look here if: the 0x4C54 Template Distribution codec changes.
#[test]
fn large_template_distribution_messages_match_knuths_bytes() {
    // knuth: src/node/test/sv2_jd_messages.cpp:428-432 (tdp-large-templates
    // head).
    let page = RequestTransactionDataTransactions {
        template_id: 0x0807_0605_0403_0201,
        transactions: vec![vec![0xaa], vec![0xbb, 0xcc]],
    };
    assert_eq!(
        round_trip(&page),
        [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x02, 0x00, 0x01, 0x00, 0x00, 0xaa,
            0x02, 0x00, 0x00, 0xbb, 0xcc
        ]
    );
    assert_eq!(framed(&page)[..6], [0x54, 0x4c, 0x03, 19, 0, 0]);
    // knuth: :433-436.
    round_trip(&RequestTransactionDataTransactions::default());
    assert!(RequestTransactionDataTransactions {
        template_id: 1,
        transactions: vec![Vec::new(); SEQ_MAX + 1],
    }
    .encode()
    .is_err());
    // knuth: :437-447: the id, the count and one B0_16M length are 13 bytes.
    let mut full = RequestTransactionDataTransactions {
        template_id: 1,
        transactions: vec![vec![0xab; FRAME_MAX - 13]],
    };
    assert_eq!(full.size(), FRAME_MAX);
    let bytes = full.encode().unwrap();
    assert_eq!(bytes.len(), FRAME_MAX);
    assert_eq!(
        RequestTransactionDataTransactions::decode(&bytes).as_ref(),
        Some(&full)
    );
    full.transactions[0].push(0);
    assert!(full.encode().is_err());
    assert!(RequestTransactionDataTransactions::decode(&vec![0; FRAME_MAX + 1]).is_none());
    // knuth: :449-453.
    let kept = RequestTransactionDataKept {
        template_id: 7,
        base_template_id: 6,
        kept: vec![0x05, 0x01],
    };
    assert_eq!(
        round_trip(&kept),
        [7, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0x02, 0x00, 0x00, 0x05, 0x01]
    );
    assert_eq!(framed(&kept)[..6], [0x54, 0x4c, 0x04, 21, 0, 0]);
    // knuth: :454-455: a base without transactions has an empty bitmap.
    round_trip(&RequestTransactionDataKept {
        template_id: 7,
        base_template_id: 6,
        kept: Vec::new(),
    });
    // knuth: :456-464.
    let mut full = RequestTransactionDataKept {
        template_id: 1,
        base_template_id: 2,
        kept: vec![0xff; FRAME_MAX - 19],
    };
    assert_eq!(full.kept.len(), MAX_KEPT);
    let bytes = full.encode().unwrap();
    assert_eq!(bytes.len(), FRAME_MAX);
    assert_eq!(
        RequestTransactionDataKept::decode(&bytes).as_ref(),
        Some(&full)
    );
    full.kept.push(0);
    assert!(full.encode().is_err());
    assert!(RequestTransactionDataKept::decode(&vec![0; FRAME_MAX + 1]).is_none());
}

// What: a Kept bitmap over a base of n transactions is exactly ceil(n / 8)
// bytes with its unused high bits clear, bit i least significant first.
// Why: Knuth's docs/sv2.md:152-155 and its test client's rebuild
// (src/node/test/sv2_template_provider.cpp:642-643, tdp-large-templates
// head).
// Look here if: `kept_bitmap_fits` or `kept_bit` changes.
#[test]
fn a_kept_bitmap_is_exactly_its_bases_length() {
    assert!(kept_bitmap_fits(&[], 0));
    assert!(!kept_bitmap_fits(&[0], 0));
    for count in [1, 7, 8, 9, 17] {
        let mut bitmap = vec![0xff; count / 8];
        if count % 8 != 0 {
            bitmap.push((1 << (count % 8)) - 1);
        }
        assert!(kept_bitmap_fits(&bitmap, count), "{count}");
        assert!((0..count).all(|index| kept_bit(&bitmap, index)));
        assert!(!kept_bit(&bitmap, count + 8));
        let mut long = bitmap.clone();
        long.push(0);
        assert!(!kept_bitmap_fits(&long, count), "{count}");
        assert!(
            !kept_bitmap_fits(&bitmap[..bitmap.len() - 1], count),
            "{count}"
        );
        if count % 8 != 0 {
            let mut high = bitmap.clone();
            *high.last_mut().unwrap() |= 0x80;
            assert!(!kept_bitmap_fits(&high, count), "{count}");
        }
    }
    // Bit 0 of byte 0 is the base's first transaction; 0x05 keeps 0 and 2.
    let kept: Vec<bool> = (0..8).map(|index| kept_bit(&[0x05], index)).collect();
    assert_eq!(kept, [true, false, true, false, false, false, false, false]);
}

// What: TemplateLimits bounds at their edges (TD-06): a maximum equal to
// block_size_limit and min_tx_size equal to either maximum are taken; one
// more, or any zero limit, is refused; the payload is exactly 36 bytes.
// Look here if: TemplateLimits changes.
#[test]
fn template_limits_hold_their_bounds_at_the_edges() {
    let good = TemplateLimits {
        template_id: 9,
        block_size_limit: 32_000_000,
        max_tx_size: 1_000_000,
        max_coinbase_size: 1_000_000,
        min_tx_size: 65,
    };
    let with = |change: &dyn Fn(&mut TemplateLimits)| {
        let mut limits = good;
        change(&mut limits);
        limits.check()
    };
    assert!(good.check().is_ok());
    assert!(with(&|l| l.max_tx_size = l.block_size_limit).is_ok());
    assert!(with(&|l| l.max_tx_size = l.block_size_limit + 1).is_err());
    assert!(with(&|l| l.max_coinbase_size = l.block_size_limit).is_ok());
    assert!(with(&|l| l.max_coinbase_size = l.block_size_limit + 1).is_err());
    assert!(with(&|l| {
        l.max_tx_size = 65;
    })
    .is_ok());
    assert!(with(&|l| {
        l.max_tx_size = 64;
    })
    .is_err());
    assert!(with(&|l| {
        l.max_coinbase_size = 65;
    })
    .is_ok());
    assert!(with(&|l| {
        l.max_coinbase_size = 64;
    })
    .is_err());
    for zero in [
        &(|l: &mut TemplateLimits| l.block_size_limit = 0) as &dyn Fn(&mut TemplateLimits),
        &|l: &mut TemplateLimits| l.max_tx_size = 0,
        &|l: &mut TemplateLimits| l.max_coinbase_size = 0,
        &|l: &mut TemplateLimits| l.min_tx_size = 0,
    ] {
        assert!(with(zero).is_err());
    }
    let payload = good.encode().unwrap();
    assert_eq!(payload.len(), 36);
    assert_eq!(TemplateLimits::decode(&payload), Some(good));
    assert!(TemplateLimits::decode(&payload[..35]).is_none());
    let mut long = payload.clone();
    long.push(0);
    assert!(TemplateLimits::decode(&long).is_none());
}

// What: byte-for-byte round-trip check against all 23 CHIP-2026-12 conformance
// vectors embedded in `test_data/chip-test-vectors.json` (0x0001 x3,
// 0x4C54 0x01..0x0A x10, 0x5052 0x00..0x07 x8, 0x4D4D 0x00..0x01 x2).
#[test]
fn chip_conformance_vectors_round_trip_exact_bytes() {
    use super::super::merge::disclosure::{
        JobLeaves, WinProof, EXTENSION as MERGE_EXT, JOB_LEAVES, WIN_PROOF,
    };
    use serde_json::Value;

    fn parse_u16_hex(v: &Value) -> u16 {
        let s = v.as_str().unwrap();
        u16::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).unwrap()
    }
    fn parse_u8_hex(v: &Value) -> u8 {
        let s = v.as_str().unwrap();
        u8::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).unwrap()
    }
    fn parse_u32_hex(v: &Value) -> u32 {
        let s = v.as_str().unwrap();
        u32::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).unwrap()
    }
    fn parse_hex(v: &Value) -> Vec<u8> {
        hex::decode(v.as_str().unwrap()).unwrap()
    }
    fn frame_to_bytes(frame: &mut stratum_core::codec_sv2::SerializedFrame) -> Vec<u8> {
        let header = frame.header();
        let payload = frame.payload();
        let mut out = Vec::with_capacity(6 + payload.len());
        out.extend_from_slice(&header.ext_type().to_le_bytes());
        out.push(header.msg_type());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes()[..3]);
        out.extend_from_slice(payload);
        out
    }

    let doc: Value =
        serde_json::from_str(include_str!("test_data/chip-test-vectors.json")).unwrap();
    let vectors = doc["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 23);

    for vec_json in vectors {
        let name = vec_json["name"].as_str().unwrap();
        let expected_ext = parse_u16_hex(&vec_json["extension_type"]);
        let expected_wire_ext = parse_u16_hex(&vec_json["wire_extension_type"]);
        let expected_channel = vec_json["channel_bit"].as_bool().unwrap();
        let expected_msg = parse_u8_hex(&vec_json["msg_type"]);
        let expected_len = vec_json["payload_len"].as_u64().unwrap() as usize;
        let expected_frame = parse_hex(&vec_json["frame_hex"]);
        assert_eq!(expected_frame.len(), 6 + expected_len, "{name}");
        let header_wire_ext = u16::from_le_bytes([expected_frame[0], expected_frame[1]]);
        let header_msg = expected_frame[2];
        let header_len =
            u32::from_le_bytes([expected_frame[3], expected_frame[4], expected_frame[5], 0])
                as usize;
        assert_eq!(header_wire_ext, expected_wire_ext, "{name}");
        assert_eq!((header_wire_ext & 0x8000) != 0, expected_channel, "{name}");
        assert_eq!(header_wire_ext & 0x7fff, expected_ext, "{name}");
        assert_eq!(header_msg, expected_msg, "{name}");
        assert_eq!(header_len, expected_len, "{name}");
        let payload = &expected_frame[6..];
        let f = &vec_json["fields"];

        let mut built = match name {
            "0x0001_request_extensions" => {
                let m = RequestExtensions::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u16);
                let expected: Vec<u16> = f["requested_extensions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(parse_u16_hex)
                    .collect();
                assert_eq!(m.requested, expected);
                m.frame().unwrap()
            }
            "0x0001_request_extensions_success" => {
                let m = RequestExtensionsSuccess::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u16);
                let expected: Vec<u16> = f["supported_extensions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(parse_u16_hex)
                    .collect();
                assert_eq!(m.supported, expected);
                m.frame().unwrap()
            }
            "0x0001_request_extensions_error_strict_bch" => {
                let m = RequestExtensionsError::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u16);
                assert_eq!(
                    m.unsupported,
                    f["unsupported_extensions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(parse_u16_hex)
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    m.required,
                    f["required_extensions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(parse_u16_hex)
                        .collect::<Vec<_>>()
                );
                m.frame().unwrap()
            }
            "0x4C54_0x01_declare_mining_job_transactions" => {
                let m = DeclareMiningJobTransactions::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                let expected: Vec<Hash> = f["txid_list"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| parse_hex(v).try_into().unwrap())
                    .collect();
                assert_eq!(m.txids, expected);
                m.frame().unwrap()
            }
            "0x4C54_0x02_provide_missing_transactions_positions" => {
                let m = ProvideMissingTransactionsPositions::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                let expected: Vec<u32> = f["unknown_tx_position_list"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_u64().unwrap() as u32)
                    .collect();
                assert_eq!(m.positions, expected);
                m.frame().unwrap()
            }
            "0x4C54_0x03_request_transaction_data_transactions" => {
                let m = RequestTransactionDataTransactions::decode(payload).expect(name);
                assert_eq!(m.template_id, f["template_id"].as_u64().unwrap());
                let expected: Vec<Vec<u8>> = f["transaction_list"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(parse_hex)
                    .collect();
                assert_eq!(m.transactions, expected);
                m.frame().unwrap()
            }
            "0x4C54_0x04_request_transaction_data_kept" => {
                let m = RequestTransactionDataKept::decode(payload).expect(name);
                assert_eq!(m.template_id, f["template_id"].as_u64().unwrap());
                assert_eq!(m.base_template_id, f["base_template_id"].as_u64().unwrap());
                assert_eq!(m.kept, parse_hex(&f["kept_hex"]));
                m.frame().unwrap()
            }
            "0x4C54_0x05_declare_mining_job_coinbase_suffix" => {
                let m = DeclareMiningJobCoinbaseSuffix::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.chunk, parse_hex(&f["coinbase_tx_suffix_chunk_hex"]));
                m.frame().unwrap()
            }
            "0x4C54_0x06_set_custom_mining_job_coinbase_outputs" => {
                let m = SetCustomMiningJobCoinbaseOutputs::decode(payload).expect(name);
                assert_eq!(m.channel_id, f["channel_id"].as_u64().unwrap() as u32);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.chunk, parse_hex(&f["coinbase_tx_outputs_chunk_hex"]));
                m.frame().unwrap()
            }
            "0x4C54_0x07_new_extended_mining_job_coinbase_suffix" => {
                let m = NewExtendedMiningJobCoinbaseSuffix::decode(payload).expect(name);
                assert_eq!(m.channel_id, f["channel_id"].as_u64().unwrap() as u32);
                assert_eq!(m.job_id, f["job_id"].as_u64().unwrap() as u32);
                assert_eq!(m.chunk, parse_hex(&f["coinbase_tx_suffix_chunk_hex"]));
                m.frame().unwrap()
            }
            "0x4C54_0x08_submit_solution_coinbase_tx" => {
                let m = SubmitSolutionCoinbaseTx::decode(payload).expect(name);
                assert_eq!(m.template_id, f["template_id"].as_u64().unwrap());
                assert_eq!(m.chunk, parse_hex(&f["coinbase_tx_chunk_hex"]));
                m.frame().unwrap()
            }
            "0x4C54_0x09_template_limits" => {
                let m = TemplateLimits::decode(payload).expect(name);
                assert_eq!(m.template_id, f["template_id"].as_u64().unwrap());
                assert_eq!(m.block_size_limit, f["block_size_limit"].as_u64().unwrap());
                assert_eq!(m.max_tx_size, f["max_tx_size"].as_u64().unwrap());
                assert_eq!(
                    m.max_coinbase_size,
                    f["max_coinbase_size"].as_u64().unwrap()
                );
                assert_eq!(m.min_tx_size, f["min_tx_size"].as_u64().unwrap() as u32);
                m.frame().unwrap()
            }
            "0x4C54_0x0A_allocate_mining_job_token_coinbase_outputs" => {
                let m = AllocateMiningJobTokenCoinbaseOutputs::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.chunk, parse_hex(&f["coinbase_tx_outputs_chunk_hex"]));
                m.frame().unwrap()
            }
            "0x5052_0x00_request_payout_outputs" => {
                let m = RequestPayoutOutputs::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.token, parse_hex(&f["mining_job_token_hex"]));
                assert_eq!(
                    m.available_payout_value,
                    f["available_payout_value"].as_u64().unwrap()
                );
                assert_eq!(m.height, f["height"].as_u64().unwrap() as u32);
                assert_eq!(
                    m.prev_hash.as_slice(),
                    parse_hex(&f["prev_hash_hex"]).as_slice()
                );
                assert_eq!(m.nbits, parse_u32_hex(&f["nbits"]));
                assert_eq!(
                    m.coinbase_script_head,
                    parse_hex(&f["coinbase_script_head_hex"])
                );
                assert_eq!(m.operator_name, f["operator_name"].as_str().unwrap());
                assert_eq!(m.node_subversion, f["node_subversion"].as_str().unwrap());
                m.frame().unwrap()
            }
            "0x5052_0x01_request_payout_outputs_success" => {
                let m = RequestPayoutOutputsSuccess::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.flags, f["flags"].as_u64().unwrap() as u32);
                assert_eq!(m.version, f["coinbase_tx_version"].as_u64().unwrap() as u32);
                assert_eq!(m.sequence, parse_u32_hex(&f["coinbase_tx_input_nSequence"]));
                assert_eq!(
                    m.locktime,
                    f["coinbase_tx_locktime"].as_u64().unwrap() as u32
                );
                assert_eq!(m.outputs, parse_hex(&f["coinbase_tx_outputs_hex"]));
                assert_eq!(m.coinbase_prefix, parse_hex(&f["coinbase_prefix_hex"]));
                m.frame().unwrap()
            }
            "0x5052_0x02_request_payout_outputs_error" => {
                let m = RequestPayoutOutputsError::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.code, f["error_code"].as_str().unwrap());
                m.frame().unwrap()
            }
            "0x5052_0x03_payout_outputs_stale" => {
                let m = PayoutOutputsStale::decode(payload).expect(name);
                m.frame().unwrap()
            }
            "0x5052_0x04_verify_payout_outputs" => {
                let m = VerifyPayoutOutputs::decode(payload).expect(name);
                assert_eq!(
                    m.request.request_id,
                    f["request_id"].as_u64().unwrap() as u32
                );
                assert_eq!(m.request.token, parse_hex(&f["mining_job_token_hex"]));
                assert_eq!(m.user_identifier, f["user_identifier"].as_str().unwrap());
                assert_eq!(
                    m.request.available_payout_value,
                    f["available_payout_value"].as_u64().unwrap()
                );
                assert_eq!(m.request.height, f["height"].as_u64().unwrap() as u32);
                assert_eq!(
                    m.request.prev_hash.as_slice(),
                    parse_hex(&f["prev_hash_hex"]).as_slice()
                );
                assert_eq!(m.request.nbits, parse_u32_hex(&f["nbits"]));
                assert_eq!(
                    m.request.coinbase_script_head,
                    parse_hex(&f["coinbase_script_head_hex"])
                );
                assert_eq!(
                    m.request.operator_name,
                    f["operator_name"].as_str().unwrap()
                );
                assert_eq!(
                    m.request.node_subversion,
                    f["node_subversion"].as_str().unwrap()
                );
                m.frame().unwrap()
            }
            "0x5052_0x05_verify_payout_outputs_success" => {
                let m = VerifyPayoutOutputsSuccess::decode(payload).expect(name);
                assert_eq!(m.0.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.0.flags, f["flags"].as_u64().unwrap() as u32);
                assert_eq!(
                    m.0.version,
                    f["coinbase_tx_version"].as_u64().unwrap() as u32
                );
                assert_eq!(
                    m.0.sequence,
                    parse_u32_hex(&f["coinbase_tx_input_nSequence"])
                );
                assert_eq!(
                    m.0.locktime,
                    f["coinbase_tx_locktime"].as_u64().unwrap() as u32
                );
                assert_eq!(m.0.outputs, parse_hex(&f["coinbase_tx_outputs_hex"]));
                assert_eq!(m.0.coinbase_prefix, parse_hex(&f["coinbase_prefix_hex"]));
                m.frame().unwrap()
            }
            "0x5052_0x06_verify_payout_outputs_error" => {
                let m = VerifyPayoutOutputsError::decode(payload).expect(name);
                assert_eq!(m.0.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.0.code, f["error_code"].as_str().unwrap());
                m.frame().unwrap()
            }
            "0x5052_0x07_payout_outputs_chunk" => {
                let m = PayoutOutputsChunk::decode(payload).expect(name);
                assert_eq!(m.request_id, f["request_id"].as_u64().unwrap() as u32);
                assert_eq!(m.chunk, parse_hex(&f["coinbase_tx_outputs_chunk_hex"]));
                m.frame().unwrap()
            }
            "0x4D4D_0x00_job_leaves" => {
                let m = JobLeaves::decode(payload).expect(name);
                assert_eq!(m.channel, f["channel_id"].as_u64().unwrap() as u32);
                assert_eq!(m.job, f["job_id"].as_u64().unwrap() as u32);
                assert_eq!(m.output.as_slice(), parse_hex(&f["output0_hex"]).as_slice());
                assert_eq!(m.disclosure.encode(), parse_hex(&f["ctmd_hex"]));
                let flat_branches: Vec<u8> = m
                    .branches
                    .iter()
                    .flat_map(|b| b.iter().flat_map(|h| h.iter().copied()))
                    .collect();
                assert_eq!(flat_branches, parse_hex(&f["aux_branches_hex"]));
                extension_frame(MERGE_EXT, JOB_LEAVES, true, &m.encode()).unwrap()
            }
            "0x4D4D_0x01_win_proof" => {
                let m = WinProof::decode(payload).expect(name);
                assert_eq!(m.channel, f["channel_id"].as_u64().unwrap() as u32);
                assert_eq!(m.job, f["job_id"].as_u64().unwrap() as u32);
                assert_eq!(
                    m.category.as_slice(),
                    parse_hex(&f["category_hex"]).as_slice()
                );
                assert_eq!(m.proof, parse_hex(&f["aux_proof_v2_hex"]));
                assert_eq!(
                    m.split.preimage().as_slice(),
                    parse_hex(&f["split_preimage_hex"]).as_slice()
                );
                extension_frame(MERGE_EXT, WIN_PROOF, true, &m.encode()).unwrap()
            }
            other => panic!("unhandled conformance vector {other}"),
        };
        assert_eq!(frame_to_bytes(&mut built), expected_frame, "{name}");
    }
}
