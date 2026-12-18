use super::*;
use crate::intercom::{
    mesh::identity::{join_local, RootAuthority},
    prekey::{PrekeyRing, PREKEY_LIFETIME_MS},
};
use crate::relay::{directory::Directory, tests::TempDir, wire::Listed};

#[test]
fn relay_manifest_endpoint_requires_exact_member_signature_and_never_marks_device() {
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", 1000, 10_000).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let publisher = Publisher { state: &state, root, device: &mesh.device, credential };
    let owner = identity::fingerprint(mesh.device.spki());
    let address = Address { owner: owner.clone(), id: "webhook/alerts".into(), generation: uuid::Uuid::new_v4() };
    let good = endpoint_row(address.clone(), "machine");
    let signed = publisher.sign_at(1, 3000, vec![good.clone()], None).unwrap();
    let mut directory = Directory::open(root, &temp.0, vec![credential.to_vec()]).unwrap();
    let listing = |signed: &[u8]| Listed { manifest: base64_encode(signed),
        member: base64_encode(credential), online: vec![] };
    let qualified = format!("webhook/alerts@{owner}");
    directory.refresh(vec![listing(&signed)], 2000).unwrap();
    assert_eq!(directory.resolve(&qualified, 2000).unwrap().endpoint().unwrap().address, address);
    assert!(directory.resolve(&qualified, 3000).is_err());
    let mut tampered = signed.clone();
    let at = tampered.windows(b"plaintext".len()).position(|w| w == b"plaintext").unwrap();
    tampered[at] = b'P';
    directory.refresh(vec![listing(&tampered)], 2000).unwrap();
    assert!(directory.resolve(&qualified, 2000).is_err());

    let mut wrong_owner = good.clone();
    wrong_owner.endpoint.as_mut().unwrap().address.owner = "a".repeat(64);
    let mut wrong_machine = good;
    wrong_machine.endpoint.as_mut().unwrap().machine = "someone-else".into();
    let mut device = row("pi/device");
    device.plaintext = Some(true);
    for invalid in [wrong_owner, wrong_machine, device, row("webhook/alerts")] {
        let signed = publisher.sign_at(2, 3000, vec![invalid], None).unwrap();
        assert!(verify(root, signed, credential.to_vec(), 2000).is_err());
    }
}

#[test]
fn relay_manifest_rejects_endpoint_expiry_shorter_than_document() {
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", 1000, 10_000).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let owner = identity::fingerprint(mesh.device.spki());
    let mut endpoint = endpoint_row(Address { owner, id: "webhook/alerts".into(), generation: uuid::Uuid::new_v4() }, "machine");
    endpoint.endpoint.as_mut().unwrap().expires_at_ms = 2500;
    let signed = sign(DOMAIN, &Document {
        root: identity::fingerprint(root), device: identity::fingerprint(mesh.device.spki()),
        spki: base64_encode(mesh.device.spki()), credential_hash: digest(credential), seq: 1,
        expires_at_ms: 3000, rows: vec![endpoint], prekey_id: None, hpke: None,
    }, &mesh.device).unwrap();
    assert!(verify(root, signed, credential.to_vec(), 2000).is_err());
}

#[test]
fn relay_manifest_rejects_document_outliving_its_prekey() {
    let now = 1_000_000;
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", now, 14 * PREKEY_LIFETIME_MS).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let announcement = PrekeyRing::default().current_or_rotate(&mesh.device, credential, root, now).unwrap();
    let key = crate::intercom::prekey::verify_announcement(root, &announcement, now).unwrap();
    let signed = sign(DOMAIN, &Document {
        root: identity::fingerprint(root), device: identity::fingerprint(mesh.device.spki()),
        spki: base64_encode(mesh.device.spki()), credential_hash: digest(credential), seq: 1,
        expires_at_ms: key.not_after_ms() + 1, rows: vec![row("pi/target")],
        prekey_id: Some(key.prekey_id()), hpke: Some(Hpke { suite: key.suite(),
            public_key: key.public_key().to_vec(), announcement: base64_encode(&announcement) }),
    }, &mesh.device).unwrap();
    assert!(verify(root, signed, credential.to_vec(), now).is_err());
}

fn row(id: &str) -> Row {
    Row {
        id: id.into(),
        name: None,
        harness: "pi".into(),
        cwd: None,
        plaintext: None,
        endpoint: None,
    }
}
fn listed(signed: &[u8], member: &[u8], session: &str) -> Listed {
    Listed {
        manifest: base64_encode(signed),
        member: base64_encode(member),
        online: vec![session.into()],
    }
}

#[test]
fn relay_manifest_persists_sequence_before_signing_and_refuses_rollback_after_reopen() {
    let temp = TempDir::new();
    let mesh_dir = temp.0.join("mesh");
    let mut mesh = RootAuthority::init(&mesh_dir, "machine", 1000, 10_000).unwrap();
    let root_bytes = mesh.authority.root_spki().to_vec();
    let root = root_bytes.as_slice();
    let member = mesh.credential.as_bytes();
    let publisher = Publisher {
        state: &mesh_dir,
        root,
        device: &mesh.device,
        credential: member,
    };
    let target = "pi/target";
    let first = publisher
        .publish(2000, 3000, vec![row(target)], None)
        .unwrap();
    assert_eq!(
        fs::read(mesh_dir.join("relay-manifest.sequence")).unwrap(),
        2000_u64.to_be_bytes()
    );
    let second = publisher
        .publish(1500, 3000, vec![row(target)], None)
        .unwrap();
    assert_eq!(
        verify(root, second.clone(), member.to_vec(), 2100)
            .unwrap()
            .evidence
            .sequence,
        2001
    );
    let mut directory = Directory::open(root, &temp.0, vec![member.to_vec()]).unwrap();
    directory
        .refresh(vec![listed(&second, member, target)], 2100)
        .unwrap();
    drop(directory);
    let mut directory = Directory::open(root, &temp.0, vec![member.to_vec()]).unwrap();
    assert!(directory
        .refresh(vec![listed(&first, member, target)], 2100)
        .is_err());
    let equivocation = publisher
        .sign_at(2001, 3000, vec![row(target)], Some([2; 32]))
        .unwrap();
    assert!(directory
        .refresh(vec![listed(&equivocation, member, target)], 2100)
        .is_err());
    directory
        .refresh(vec![listed(&second, member, target)], 2100)
        .unwrap();
    let handle = directory.resolve("pi/target@machine", 2100).unwrap();
    assert!(directory.resolve(target, 2100).is_err());
    directory.pin_bare(handle.clone(), 2100).unwrap();
    assert_eq!(directory.resolve(target, 2100).unwrap(), handle);
    assert!(directory.resolve(target, 3000).is_err());
    directory.refresh(vec![listed(&second, member, target)], 3000).unwrap();
    assert!(directory.resolve(target, 3000).is_err());
    let recover_after_expiry = publisher
        .sign_at(2000, 4000, vec![row(target)], None)
        .unwrap();
    assert!(directory
        .refresh(vec![listed(&recover_after_expiry, member, target)], 3000)
        .is_err());
    assert!(directory.resolve(target, 3000).is_err());
    let pinned = handle;
    let renewed = mesh
        .authority
        .renew(member, mesh.device.spki(), 3100, 10_000)
        .unwrap();
    let renewed_publisher = Publisher {
        credential: renewed.as_bytes(),
        ..publisher
    };
    let renewed_signed = renewed_publisher
        .sign_at(1999, 5000, vec![row(target)], None)
        .unwrap();
    directory
        .refresh(
            vec![listed(&renewed_signed, renewed.as_bytes(), target)],
            3100,
        )
        .unwrap();
    assert!(directory.resolve(target, 3100).is_err());
    assert!(directory.pin_bare(pinned, 3100).is_err());
    assert!(directory
        .refresh(vec![listed(&recover_after_expiry, member, target)], 3100)
        .is_err());
    fs::write(
        mesh_dir.join("relay-manifest.sequence"),
        u64::MAX.to_be_bytes(),
    )
    .unwrap();
    assert!(publisher
        .publish(3100, 4000, vec![row(target)], None)
        .is_err());
}

#[test]
fn endpoint_manifest_survives_supported_peer_clock_skew() {
    let now = 1_000_000;
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", now, 14 * PREKEY_LIFETIME_MS).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let signed = Publisher { state: &state, root, device: &mesh.device, credential }
        .publish_endpoints(now, vec![endpoint_row(Address {
            owner: identity::fingerprint(mesh.device.spki()), id: "webhook/alerts".into(),
            generation: uuid::Uuid::new_v4(),
        }, "machine")]).unwrap();
    assert!(verify(root, signed, credential.to_vec(), now + crate::intercom::prekey::CLOCK_SKEW_MS).is_ok());
}

#[test]
fn relay_manifest_lock_lives_beside_replaceable_identity_directory() {
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", 1000, 10_000).unwrap();
    Publisher { state: &state, root: mesh.authority.root_spki(), device: &mesh.device,
        credential: mesh.credential.as_bytes() }
        .publish(1000, 3000, vec![row("pi/target")], None).unwrap();
    assert!(!state.join("relay-manifest.lock").exists());
    assert!(temp.0.join(".mesh-relay-manifest.lock").exists());
}

#[test]
fn publish_e2ee_rejects_expired_prekey_without_reserving_sequence() {
    let now = 1_000_000;
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", now, 14 * PREKEY_LIFETIME_MS).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let announcement = PrekeyRing::default().current_or_rotate(&mesh.device, credential, root, now).unwrap();
    let expiry = crate::intercom::prekey::verify_announcement(root, &announcement, now).unwrap().not_after_ms();
    let publisher = Publisher { state: &state, root, device: &mesh.device, credential };
    assert!(publisher.publish_e2ee(expiry, vec![row("pi/target")], &announcement).is_err());
    assert!(!state.join("relay-manifest.sequence").exists());
}

#[test]
fn publish_e2ee_rejects_not_yet_valid_member_without_reserving_sequence() {
    let now = 1_000_000;
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", now, 14 * PREKEY_LIFETIME_MS).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let announcement = PrekeyRing::default()
        .current_or_rotate(&mesh.device, credential, root, now)
        .unwrap();
    let publisher = Publisher {
        state: &state,
        root,
        device: &mesh.device,
        credential,
    };
    assert!(publisher
        .publish_e2ee(now - 1, vec![row("pi/target")], &announcement)
        .is_err());
    assert!(
        !state.join("relay-manifest.sequence").exists(),
        "invalid member presentation burned a manifest sequence",
    );
}

#[test]
fn relay_directory_isolates_invalid_member_manifest() {
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", 1000, 10_000).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let signed = Publisher { state: &state, root, device: &mesh.device, credential }
        .publish(1000, 3000, vec![row("pi/target")], None).unwrap();
    let mut directory = Directory::open(root, &temp.0, vec![credential.to_vec()]).unwrap();
    directory.refresh(vec![Listed { manifest: base64_encode(b"invalid"),
        member: base64_encode(credential), online: vec!["pi/bad".into()] },
        listed(&signed, credential, "pi/target")], 1000).unwrap();
    assert!(directory.resolve("pi/target@machine", 1000).is_ok());
}

#[test]
fn relay_directory_rejects_rollback_and_endpoint_resurrection_for_credential_lifetime() {
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mesh = RootAuthority::init(&state, "machine", 1000, 10_000).unwrap();
    let root = mesh.authority.root_spki();
    let credential = mesh.credential.as_bytes();
    let publisher = Publisher { state: &state, root, device: &mesh.device, credential };
    let target = "pi/target";
    let endpoint_id = "webhook/alerts";
    let owner = identity::fingerprint(mesh.device.spki());
    let m0 = publisher.sign_at(50, 4000, vec![row(target)], None).unwrap();
    let m1 = publisher.sign_at(100, 4000, vec![endpoint_row(Address {
        owner: owner.clone(), id: endpoint_id.into(), generation: uuid::Uuid::new_v4(),
    }, "machine")], None).unwrap();
    let m2 = publisher.sign_at(200, 3000, vec![row(target)], None).unwrap();
    let mut directory = Directory::open(root, &temp.0, vec![credential.to_vec()]).unwrap();
    directory.refresh(vec![listed(&m2, credential, target)], 2000).unwrap();
    assert!(directory.refresh(vec![listed(&m0, credential, target)], 3000).is_err());
    assert!(directory.refresh(vec![Listed { manifest: base64_encode(&m1),
        member: base64_encode(credential), online: vec![] }], 3000).is_err());
    assert!(directory.resolve(&format!("{endpoint_id}@{owner}"), 3000).is_err());
}

#[test]
fn relay_directory_accepts_renewed_sender_before_manifest_refresh() {
    let temp = TempDir::new();
    let state = temp.0.join("mesh");
    let mut mesh = RootAuthority::init(&state, "machine", 1000, 10_000).unwrap();
    let root = mesh.authority.root_spki().to_vec();
    let credential = mesh.credential.as_bytes().to_vec();
    let device = identity::fingerprint(mesh.device.spki());
    let signed = Publisher { state: &state, root: &root, device: &mesh.device, credential: &credential }
        .publish(1000, 3000, vec![row("pi/target")], None).unwrap();
    let mut directory = Directory::open(&root, &temp.0, vec![credential.clone()]).unwrap();
    directory.refresh(vec![listed(&signed, &credential, "pi/target")], 1000).unwrap();
    let renewed = mesh.authority.renew(&credential, mesh.device.spki(), 1100, 20_000).unwrap();
    assert!(directory.accepts_sender(&device, renewed.as_bytes(), 1100));
    assert!(directory.accepts_sender(&device, &credential, 1100));
    assert!(!directory.accepts_sender(&"a".repeat(64), renewed.as_bytes(), 1100));
}

#[test]
fn relay_manifest_resolver_refuses_unsigned_ambiguous_and_suppressed_evidence() {
    let temp = TempDir::new();
    let a_path = temp.0.join("a");
    let b_path = temp.0.join("b");
    let mut a = RootAuthority::init(&a_path, "machine", 1000, 10_000).unwrap();
    let invite = a.authority.create_invite(1000, 10_000, vec![]).unwrap();
    let b = join_local(&b_path, invite.expose_secret(), "machine", 1000).unwrap();
    let b_member = a
        .authority
        .admit_first(b.credential.as_bytes(), b.device.spki(), 1000, 10_000)
        .unwrap();
    let root = a.authority.root_spki();
    let a_member = a.credential.as_bytes();
    let target = "pi/target";
    let a_signed = Publisher {
        state: &a_path,
        root,
        device: &a.device,
        credential: a_member,
    }
    .publish(1000, 2000, vec![row(target)], Some([1; 32]))
    .unwrap();
    let b_signed = Publisher {
        state: &b_path,
        root,
        device: &b.device,
        credential: b_member.as_bytes(),
    }
    .publish(1000, 2000, vec![row(target)], Some([2; 32]))
    .unwrap();
    let a_list = listed(&a_signed, a_member, target);
    let b_list = listed(&b_signed, b_member.as_bytes(), target);
    let mut directory = Directory::open(root, &temp.0, vec![a_member.to_vec()]).unwrap();
    directory.refresh(vec![listed(&a_signed, b_member.as_bytes(), target)], 1000).unwrap();
    assert!(directory.resolve("pi/target@machine", 1000).is_err());
    assert!(directory
        .refresh(vec![listed(&a_signed, a_member, "pi/unsigned")], 1000)
        .is_err());
    directory.refresh(
        vec![listed(&a_signed[..a_signed.len() - 64], a_member, target)], 1000,
    ).unwrap();
    assert!(directory.resolve("pi/target@machine", 1000).is_err());
    directory.refresh(vec![a_list.clone()], 1000).unwrap();
    let target_a = directory.resolve("pi/target@machine", 1000).unwrap();
    directory.pin_bare(target_a.clone(), 1000).unwrap();
    directory
        .refresh(vec![a_list, b_list.clone()], 1000)
        .unwrap();
    assert!(directory.resolve("pi/target@machine", 1000).is_err());
    assert_eq!(
        directory
            .resolve(&format!("pi/target@{}", target_a.device()), 1000)
            .unwrap(),
        target_a
    );
    directory.refresh(vec![b_list], 1000).unwrap();
    assert!(directory.resolve(target, 1000).is_err());
    assert!(directory.resolve("pi/target@machine", 1000).is_err());
}
