use super::{direct, direct::DirectReader, pb, relay, Reader, CHUNK, MAX_FRAME};
use crate::intercom::mesh::handshake::base64_encode;
use crate::relay::endpoint;
use crate::relay::submission::Submission;
use crate::relay::wire::{Outcome, Push, Request};
use pb::frame::Kind;
use prost::Message as _;
use serde_json::{json, Value};

fn b64(text: &str) -> String {
    base64_encode(text.as_bytes())
}

/// What a v2 peer reads after `value` was sent to it.
fn through(value: &Value) -> Value {
    let bytes = direct::encode(value).expect("encodes").encode_to_vec();
    let mut reader = DirectReader::default();
    let mut read = None;
    for message in super::split(bytes) {
        read = reader.read(&message).expect("decodes");
    }
    read.expect("a value")
}

#[test]
fn every_direct_frame_reads_as_it_was_sent() {
    let row = json!({"id":"pi/a","harness":"pi","name":"n","cwd":"/w","status":"idle",
        "notify_idle":true,"model":null,"machine_id":""});
    for value in [
        json!({"type":"send","id":"r","to":"pi/a","reply_to":"pi/b","from_mode":"prompting",
            "body":"héllo\n","message_id":"m","created_at_ms":1,"expires_at_ms":2}),
        json!({"type":"send","id":"r","to":"webhook/h","from_mode":"bypass","body":"",
            "message_id":"m"}),
        json!({"type":"send","id":"r","rpc_reply":true,"message_id":"m","status":"accepted",
            "last_hop":"unencrypted"}),
        json!({"type":"receipt","message_id":"m","from":"pi/a","status":"unknown_session",
            "drop_reason":"why"}),
        json!({"type":"snapshot","machine_id":"mac","sessions":[row, {"id":"claude/b","name":7}]}),
        json!({"type":"snapshot","machine_id":"mac","sessions":[],
            "endpoints":{"member":b64("member"),"manifest":b64("manifest")}}),
        json!({"type":"idle_subscribe","id":"r","machine_id":"mac","session_id":"pi/a",
            "watcher":"pi/b","subscription_id":"s"}),
        json!({"type":"idle_cancel","id":"r","machine_id":"mac","watcher":"pi/b",
            "subscription_id":"s","session_id":"pi/a"}),
        json!({"type":"idle_notice","id":"r","machine_id":"mac","subscription_id":"s",
            "watcher":"pi/b","from":"pi/a","status":"idle"}),
        json!({"type":"idle_subscribe","id":"r","rpc_reply":true,"subscription_id":"s",
            "status":"subscribed"}),
        json!({"type":"idle_cancel","id":"r","rpc_reply":true,"subscription_id":"s"}),
        json!({"type":"error","id":"r","rpc_reply":true,"code":"refused","message":"no"}),
        json!({"type":"status","id":"r"}),
        json!({"type":"agent_prompt","id":"r","op":"agent_prompt","session_id":"pi/a",
            "text":"go","n":[1,{"k":null}]}),
        json!({"type":"status","id":"r","rpc_reply":true,"report":{"a":1}}),
        json!({"type":"agent_read","id":"r","rpc_reply":true,"output":"x"}),
        json!({"type":"mesh_endpoints","v":1,"listen_port":7,"addrs":["1.2.3.4:5"],
            "known":[{"fp":"f","name":"n","addrs":["1.2.3.4:5"]}],"root_device":b64("root")}),
        json!({"type":"root_transfer","v":1,"id":"r","root_pkcs8":"00ff",
            "registry":{"members":[]}}),
        json!({"type":"root_transfer_ack","v":1,"id":"r","rpc_reply":true,"ok":false,
            "error":"e"}),
        json!({"type":"credential","v":1,"credential":b64("c")}),
        json!({"type":"presentation","v":1,"presentation":b64("p")}),
        json!({"type":"credential_bundle","v":1,"credentials":[b64("c"), b64("d")]}),
    ] {
        assert_eq!(through(&value), value);
    }
}

#[test]
fn a_large_frame_is_cut_and_rebuilt_with_others_between_its_chunks() {
    let value = json!({"type":"send","id":"r","to":"pi/a","from_mode":"prompting",
        "body":"x".repeat(900 * 1024),"message_id":"m"});
    let pieces = super::split(direct::encode(&value).unwrap().encode_to_vec());
    assert!(pieces.len() > 50 && pieces.iter().all(|piece| piece.len() <= CHUNK + 16));
    let receipt = json!({"type":"receipt","message_id":"m","from":"pi/a","status":"read"});
    let receipt_bytes = direct::encode(&receipt).unwrap().encode_to_vec();
    let mut reader = DirectReader::default();
    assert_eq!(reader.read(&pieces[0]), Ok(None));
    assert_eq!(reader.read(&receipt_bytes), Ok(Some(receipt)));
    for piece in &pieces[1..pieces.len() - 1] {
        assert_eq!(reader.read(piece), Ok(None));
    }
    assert_eq!(reader.read(pieces.last().unwrap()), Ok(Some(value)));
}

// What version 1 cuts short or refuses with an answer must not end the link:
// those who handle the value do the same in both versions.
#[test]
fn what_is_over_a_count_or_size_is_handed_on() {
    let many = |n: usize| vec!["1.2.3.4:5"; n];
    for value in [
        json!({"type":"mesh_endpoints","v":1,"listen_port":7,"addrs":many(20),
            "known":vec![json!({"fp":"f","name":"n","addrs":many(10)}); 70]}),
        json!({"type":"credential_bundle","v":1,"credentials":vec![b64("c"); 300]}),
    ] {
        assert_eq!(through(&value), value);
    }
    for request in [
        Request::Send {
            v: 1,
            id: "r".into(),
            submission: Submission {
                member: b64("m"),
                opaque: base64_encode(&vec![0; 640 * 1024 + 1]),
            },
        },
        Request::PlaintextEndpointSubmit {
            v: 1,
            id: "r".into(),
            submission: endpoint::Submission {
                v: endpoint::VERSION,
                plaintext: true,
                body: "x".repeat(64 * 1024 + 1),
                member: b64("m"),
                authorization: b64("a"),
            },
        },
    ] {
        let read = Request::try_from(relay::request(&request).expect("encodes"))
            .expect("handed to the dispatcher");
        same(&read, &request);
    }
}

#[test]
fn a_directory_delta_is_refused_until_one_is_sent() {
    let delta = super::frame(
        "",
        Kind::Directory(pb::Directory {
            revision: 2,
            base_revision: 1,
            ..Default::default()
        }),
    );
    assert!(DirectReader::default()
        .read(&delta.encode_to_vec())
        .is_err());
}

#[test]
fn invalid_input_is_refused() {
    let direct = |kind| super::frame("r", kind).encode_to_vec();
    let chunk = |total_len, len| {
        direct(Kind::Chunk(pb::Chunk {
            total_len,
            data: vec![0; len],
        }))
    };
    let bad: Vec<(&str, Vec<u8>)> = vec![
        ("no kind", pb::Frame::default().encode_to_vec()),
        ("garbage", vec![0xff; 40]),
        ("status 0", direct(Kind::SendAck(pb::SendAck::default()))),
        (
            "unknown status",
            direct(Kind::Receipt(pb::Receipt {
                status: 99,
                ..Default::default()
            })),
        ),
        ("idle kind 0", direct(Kind::Idle(pb::Idle::default()))),
        (
            "one send time",
            direct(Kind::Send(pb::Send {
                created_at_ms: Some(1),
                ..Default::default()
            })),
        ),
        (
            "unknown remote op",
            direct(Kind::RemoteOp(pb::RemoteOp {
                op: "shell".into(),
                request_json: b"{}".to_vec(),
            })),
        ),
        (
            "relay kind on direct",
            direct(Kind::Push(pb::Push::default())),
        ),
        (
            "credit without feature",
            direct(Kind::Credit(pb::Credit::default())),
        ),
        ("chunk with no start", chunk(0, 10)),
        ("chunk too large", chunk(CHUNK as u32 * 2, CHUNK + 1)),
        ("transfer too large", chunk(MAX_FRAME as u32 + 1, 10)),
        ("chunk past its total", chunk(5, 10)),
        ("empty chunk", chunk(5, 0)),
    ];
    for (name, bytes) in bad {
        assert!(DirectReader::default().read(&bytes).is_err(), "{name}");
    }
    let mut reader = Reader::default();
    assert!(reader.read(&chunk(100, 10)).unwrap().is_none());
    assert!(
        reader.read(&chunk(100, 10)).is_err(),
        "a second first chunk"
    );

    let request = |id: &str, op| {
        Request::try_from(super::frame(
            id,
            Kind::RelayRequest(pb::RelayRequest { op: Some(op) }),
        ))
    };
    use pb::relay_request::Op;
    let claim = Op::EndpointClaim(pb::Empty {});
    assert!(request("ok", claim.clone()).is_ok());
    assert!(request("", claim.clone()).is_err());
    assert!(request("a b", claim.clone()).is_err());
    assert!(request(&"a".repeat(129), claim).is_err());
}

#[test]
fn random_bytes_never_panic() {
    // xorshift, and real frames with a few bytes changed.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let real = direct::encode(&json!({"type":"snapshot","machine_id":"m",
        "sessions":[{"id":"pi/a","harness":"pi","x":1}]}))
    .unwrap()
    .encode_to_vec();
    for round in 0..20_000 {
        let mut bytes = if round % 2 == 0 {
            real.clone()
        } else {
            vec![0; (next() % 200) as usize]
        };
        for _ in 0..=next() % 8 {
            if !bytes.is_empty() {
                let at = next() as usize % bytes.len();
                bytes[at] = next() as u8;
            }
        }
        let _ = DirectReader::default().read(&bytes);
        if let Ok(Some((frame, _))) = Reader::default().read(&bytes) {
            let _ = Request::try_from(frame.clone());
            let _ = relay::Inbound::try_from(frame);
        }
    }
    // Many empty repeated elements are the most a megabyte can be made to cost.
    let mut packed = vec![0x8a, 0x01];
    prost::encoding::encode_varint((MAX_FRAME - 16) as u64, &mut packed);
    packed.extend([0x22, 0x00].repeat((MAX_FRAME - 16) / 2));
    assert!(packed.len() <= MAX_FRAME);
    let _ = DirectReader::default().read(&packed);
}

fn same<T: serde::Serialize>(left: &T, right: &T) {
    assert_eq!(
        serde_json::to_value(left).unwrap(),
        serde_json::to_value(right).unwrap()
    );
}

#[test]
fn every_relay_frame_reads_as_it_was_sent() {
    let s = b64("signed\0\u{1}bytes");
    let claim =
        json!({"origin":"o","message_id":"m","nonce":"6f9619ff-8b86-4011-b42d-00cf4fc964ff"});
    let submission = json!({"v":1,"plaintext":true,"body":"b","member":s,"authorization":s});
    let receipt = json!({"member":s,"proof":s});
    let listed = json!({"manifest":s,"member":s,"online":["pi/a"]});
    for value in [
        json!({"type":"list","v":1,"id":"r"}),
        json!({"type":"list","v":1,"id":"r","revision":"","watch":true}),
        json!({"type":"list","v":1,"id":"r","revision":"abc"}),
        json!({"type":"snapshot","v":1,"id":"r","member":s,"manifest":s}),
        json!({"type":"send","v":1,"id":"r","submission":{"member":s,"opaque":s}}),
        json!({"type":"plaintext_endpoint_submit","v":1,"id":"r","submission":submission}),
        json!({"type":"endpoint_claim","v":1,"id":"r"}),
        json!({"type":"endpoint_finish","v":1,"id":"r","claim":claim,"receipt":receipt}),
        json!({"type":"endpoint_finish","v":1,"id":"r","claim":claim,"receipt":null,
            "unknown":true}),
        json!({"type":"endpoint_status","v":1,"id":"r","message_id":"m"}),
        json!({"type":"receipt","v":1,"id":"r","origin_device_id":"d","message_id":"m",
            "status":"delivered","proof":s}),
        json!({"type":"authority_reply","v":1,"id":"r","request_id":"q","member":s}),
        json!({"type":"authority_reply","v":1,"id":"r","request_id":"q","error":"no"}),
        json!({"type":"renew_member","v":1,"id":"r"}),
        json!({"type":"flow","v":1,"id":"r","paused":["pi/a"],"deliveries":9,"bytes":10}),
    ] {
        let sent: Request = serde_json::from_value(value).unwrap();
        let bytes = relay::request(&sent).expect("encodes").encode_to_vec();
        let read = Request::try_from(pb::Frame::decode(bytes.as_slice()).unwrap()).unwrap();
        same(&read, &sent);
    }
    for value in [
        json!({"type":"list","manifests":[listed]}),
        json!({"type":"list","manifests":[],"revision":"abc"}),
        json!({"type":"list_unchanged"}),
        json!({"type":"flow_ack"}),
        json!({"type":"snapshot","applied":["a"],"conflicts":[]}),
        json!({"type":"accepted","message_id":"m","status":"queued","deduplicated":true}),
        json!({"type":"endpoint_queued","message_id":"m","deduplicated":false}),
        json!({"type":"endpoint_claimed","item":null}),
        json!({"type":"endpoint_claimed","item":{"dispatch_deadline_ms":1,"claim":claim,
            "submission":submission}}),
        json!({"type":"endpoint_finished"}),
        json!({"type":"endpoint_state","live":true,"receipt":receipt,"unknown":true}),
        json!({"type":"endpoint_state","live":false,"receipt":null}),
        json!({"type":"receipt_ack","message_id":"m","status":"read"}),
        json!({"type":"authority_ack"}),
        json!({"type":"renewed","member":s}),
        json!({"type":"error","code":"c","message":"m"}),
    ] {
        let sent: Outcome = serde_json::from_value(value).unwrap();
        let bytes = relay::reply("r", &sent).expect("encodes").encode_to_vec();
        match relay::Inbound::try_from(pb::Frame::decode(bytes.as_slice()).unwrap()).unwrap() {
            relay::Inbound::Reply { id, outcome } => {
                assert_eq!(id, "r");
                same(&outcome, &sent);
            }
            relay::Inbound::Push(_) => panic!("a reply"),
        }
    }
    for value in [
        json!({"type":"deliver","origin_device_id":"d","member":s,"dispatch_deadline_ms":3,
            "routing":{"message_id":"m","expected_recipient_device_id":"e","to_session":"pi/a",
                "from_session":null,"reply_to":"pi/b","from_mode":"prompting","created_at_ms":1,
                "expires_at_ms":2},"opaque":s}),
        json!({"type":"receipt","message_id":"m","status":"delivered","authority":"recipient",
            "proof":s}),
        json!({"type":"receipt","message_id":"m","status":"held","authority":"relay"}),
        json!({"type":"authority_request","request_id":"q","kind":"k","device_spki":s,
            "presentation":s}),
        json!({"type":"directory","revision":"overflow"}),
    ] {
        let sent: Push = serde_json::from_value(value).unwrap();
        let bytes = relay::push(&sent).expect("encodes").encode_to_vec();
        match relay::Inbound::try_from(pb::Frame::decode(bytes.as_slice()).unwrap()).unwrap() {
            relay::Inbound::Push(read) => same(&read, &sent),
            relay::Inbound::Reply { .. } => panic!("a push"),
        }
    }
}

#[test]
fn signed_bytes_cross_unchanged() {
    // Not canonical JSON and not UTF-8: nothing may decode and rewrite it.
    let signed: Vec<u8> = (0..=255).chain(*b"{ \"z\":1,\"a\":2 }").collect();
    let text = base64_encode(&signed);
    let value = json!({"type":"snapshot","machine_id":"m","sessions":[],
        "endpoints":{"member":text,"manifest":text}});
    let frame = direct::encode(&value).unwrap();
    let Some(Kind::Directory(directory)) = &frame.kind else {
        panic!("a directory");
    };
    assert_eq!(directory.endpoints.as_ref().unwrap().manifest, signed);
    assert_eq!(through(&value)["endpoints"]["manifest"], json!(text));
    let request: Request = serde_json::from_value(
        json!({"type":"send","v":1,"id":"r","submission":{"member":text,"opaque":text}}),
    )
    .unwrap();
    let Some(Kind::RelayRequest(pb::RelayRequest {
        op: Some(pb::relay_request::Op::Send(submission)),
    })) = relay::request(&request).unwrap().kind
    else {
        panic!("a send");
    };
    assert_eq!(submission.opaque, signed);
    // Text that would not come back the same is not sent at all.
    let loose = json!({"type":"credential","v":1,"credential":"YQ"});
    assert!(direct::encode(&loose).is_none());
}

#[test]
fn the_generated_code_matches_the_schema() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema = protox::compile(["wire.proto"], [root.join("proto")]).unwrap();
    let out = std::env::temp_dir().join(format!("famulus-pb-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&out).unwrap();
    prost_build::Config::new()
        .out_dir(&out)
        .compile_fds(schema)
        .unwrap();
    let generated = std::fs::read_to_string(out.join("famulus.wire.v2.rs")).unwrap();
    std::fs::remove_dir_all(&out).unwrap();
    let path = root.join("src/wire/pb.rs");
    let checked_in = std::fs::read_to_string(&path).unwrap_or_default();
    if checked_in.replace('\r', "") != generated.replace('\r', "") {
        std::fs::write(&path, &generated).unwrap();
        panic!("src/wire/pb.rs did not match the schema; it has been rewritten, commit it");
    }
}
