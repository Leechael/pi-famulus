use super::*;
use crate::intercom::mesh::identity::{join_local, RootAuthority};
use crate::relay::{directory::Directory, tests::TempDir, wire::Listed};

fn row(id: &str) -> Row {
    Row {
        id: id.into(),
        name: None,
        harness: "pi".into(),
        cwd: None,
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
    assert!(directory
        .refresh(vec![listed(&second, member, target)], 3000)
        .is_err());
    let recover_after_expiry = publisher
        .sign_at(2000, 4000, vec![row(target)], None)
        .unwrap();
    directory
        .refresh(vec![listed(&recover_after_expiry, member, target)], 3000)
        .unwrap();
    assert!(directory.resolve(target, 3000).is_err());
    let fingerprint = format!("{target}@{}", handle.device());
    let pinned = directory.resolve(&fingerprint, 3000).unwrap();
    directory.pin_bare(pinned.clone(), 3000).unwrap();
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
    assert!(directory
        .refresh(vec![listed(&a_signed, b_member.as_bytes(), target)], 1000)
        .is_err());
    assert!(directory
        .refresh(vec![listed(&a_signed, a_member, "pi/unsigned")], 1000)
        .is_err());
    assert!(directory
        .refresh(
            vec![listed(&a_signed[..a_signed.len() - 64], a_member, target)],
            1000
        )
        .is_err());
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
