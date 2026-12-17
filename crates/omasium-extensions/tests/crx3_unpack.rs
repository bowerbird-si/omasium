use omasium_extensions::{
    CRX3_MAGIC, Crx3VerifyMode, ExtensionsError, SyntheticZipEntry, UnpackLimits,
    build_signed_crx3_ecdsa, build_zip_bytes, crx_id_to_extension_id,
    extension_id_from_manifest_key, extension_id_to_crx_id, is_valid_extension_id,
    parse_and_verify_crx3, parse_crx3_with_mode, unpack_crx3_bytes, unpack_zip_safe,
    validate_zip_entry_path,
};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn sample_manifest_json() -> Vec<u8> {
    br#"{
        "manifest_version": 3,
        "name": "Omasium Test Extension",
        "version": "1.2.3",
        "action": { "default_popup": "popup.html" }
    }"#
    .to_vec()
}

#[test]
fn chrome_extension_id_matches_phase3_fixture_keys() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let vault_manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace_root.join("fixtures/auth-probe/ext-vault-sim/manifest.json"))
            .expect("read ext-vault-sim manifest"),
    )
    .expect("parse ext-vault-sim manifest");
    let conflict_manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            workspace_root.join("fixtures/auth-probe/ext-passkey-conflict/manifest.json"),
        )
        .expect("read ext-passkey-conflict manifest"),
    )
    .expect("parse ext-passkey-conflict manifest");

    let vault_id = extension_id_from_manifest_key(vault_manifest["key"].as_str().unwrap())
        .expect("compute ext-vault-sim id");
    let conflict_id = extension_id_from_manifest_key(conflict_manifest["key"].as_str().unwrap())
        .expect("compute ext-passkey-conflict id");

    assert_eq!(vault_id, "elgpfapolkelpdjbclojcmcphefljcek");
    assert_eq!(conflict_id, "gkoleaiakiefjffijmigmpabmbfoheof");
    assert!(is_valid_extension_id(&vault_id));
    assert!(is_valid_extension_id(&conflict_id));

    let raw = extension_id_to_crx_id(&vault_id).expect("decode crx_id");
    assert_eq!(crx_id_to_extension_id(&raw), vault_id);
    assert!(!is_valid_extension_id("too_short"));
    assert!(!is_valid_extension_id("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"));
}

#[test]
fn synthetic_crx3_ecdsa_parse_verify_and_atomic_unpack() {
    let zip = build_zip_bytes(&[
        SyntheticZipEntry::file("manifest.json", sample_manifest_json(), true),
        SyntheticZipEntry::dir("js/"),
        SyntheticZipEntry::file("js/background.js", b"console.log('ready');".to_vec(), true),
        SyntheticZipEntry::file("popup.html", b"<!doctype html><h1>Hi</h1>".to_vec(), false),
    ])
    .expect("build zip");

    let (crx, expected_id) = build_signed_crx3_ecdsa(&zip).expect("sign crx3");
    assert!(is_valid_extension_id(&expected_id));

    let parsed = parse_and_verify_crx3(&crx, Some(&expected_id), 1024 * 1024)
        .expect("parse and verify crx3");
    assert_eq!(parsed.extension_id, expected_id);
    assert_eq!(parsed.verification.ecdsa_proof_count, 1);
    assert_eq!(parsed.verification.rsa_proof_count, 0);
    assert!(parsed.verification.signatures_verified);
    assert_eq!(parsed.zip_payload, zip.as_slice());

    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("unpacked");
    let unpacked = unpack_crx3_bytes(&crx, &target, Some(&expected_id), &UnpackLimits::default())
        .expect("unpack crx3");

    assert_eq!(unpacked.extension_id, expected_id);
    assert_eq!(unpacked.file_count, 3);
    assert!(target.join("manifest.json").is_file());
    assert_eq!(
        fs::read_to_string(target.join("js/background.js")).unwrap(),
        "console.log('ready');"
    );
    assert_eq!(
        fs::read_to_string(target.join("popup.html")).unwrap(),
        "<!doctype html><h1>Hi</h1>"
    );

    // Ensure no leftover staging directories remain next to target.
    let sibling_names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(sibling_names, vec!["unpacked"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(target.join("manifest.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}

#[test]
fn crx3_rejects_tampering_wrong_magic_wrong_version_and_id_mismatch() {
    let zip = build_zip_bytes(&[SyntheticZipEntry::file(
        "manifest.json",
        sample_manifest_json(),
        true,
    )])
    .unwrap();
    let (crx, expected_id) = build_signed_crx3_ecdsa(&zip).unwrap();

    // 1. Bad magic
    let mut bad_magic = crx.clone();
    bad_magic[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        parse_and_verify_crx3(&bad_magic, None, 1024 * 1024),
        Err(ExtensionsError::InvalidCrxMagic)
    ));

    // 2. Unsupported CRX version (v2)
    let mut crx2 = crx.clone();
    crx2[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        parse_and_verify_crx3(&crx2, None, 1024 * 1024),
        Err(ExtensionsError::UnsupportedCrxVersion { version: 2 })
    ));

    // 3. Expected ID mismatch
    let wrong_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    assert_ne!(wrong_id, expected_id);
    assert!(matches!(
        parse_and_verify_crx3(&crx, Some(wrong_id), 1024 * 1024),
        Err(ExtensionsError::ExpectedExtensionIdMismatch { .. })
    ));

    // 4. Tamper with a byte inside the trailing ZIP payload -> signature MUST fail
    let mut tampered = crx.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert!(matches!(
        parse_and_verify_crx3(&tampered, Some(&expected_id), 1024 * 1024),
        Err(ExtensionsError::SignatureVerificationFailed { .. })
    ));

    // 5. Structural-only mode rejects missing proofs
    let mut no_proof_crx = Vec::new();
    no_proof_crx.extend_from_slice(CRX3_MAGIC);
    no_proof_crx.extend_from_slice(&3u32.to_le_bytes());
    // SignedData { crx_id = 16 bytes of 0x11 }, field 10000 in CrxFileHeader
    let mut signed_data = vec![0x0a, 16];
    signed_data.extend_from_slice(&[0x11; 16]);
    let mut header = Vec::new();
    // field 10000, wire type 2 => tag = (10000 << 3) | 2 = 80002 = 0x82 0xf1 0x04
    header.extend_from_slice(&[0x82, 0xf1, 0x04, signed_data.len() as u8]);
    header.extend_from_slice(&signed_data);
    no_proof_crx.extend_from_slice(&(header.len() as u32).to_le_bytes());
    no_proof_crx.extend_from_slice(&header);
    no_proof_crx.extend_from_slice(&zip);
    assert!(matches!(
        parse_crx3_with_mode(
            &no_proof_crx,
            None,
            1024 * 1024,
            Crx3VerifyMode::StructuralAndKeyBindingOnly
        ),
        Err(ExtensionsError::NoAsymmetricProofs)
    ));
}

#[test]
fn zip_slip_path_traversal_and_symlinks_are_strictly_rejected() {
    let unsafe_paths = [
        "../escape.js",
        "nested/../../escape.js",
        "/etc/passwd",
        "dir\\evil.js",
        "C:evil.js",
        "a//b.js",
        "./manifest.json",
        "bad\0name.js",
    ];

    for bad in unsafe_paths {
        assert!(
            matches!(
                validate_zip_entry_path(bad, false, 32),
                Err(ExtensionsError::ZipPathTraversal { .. })
            ),
            "expected ZipPathTraversal for `{bad}`"
        );
    }

    let dir = tempdir().unwrap();

    // Zip-slip inside an actual ZIP archive leaves zero files on disk.
    let traversal_zip = build_zip_bytes(&[
        SyntheticZipEntry::file("manifest.json", sample_manifest_json(), false),
        SyntheticZipEntry::file("../pwned.txt", b"nope".to_vec(), false),
    ])
    .unwrap();
    let target_a = dir.path().join("target_a");
    let err = unpack_zip_safe(&traversal_zip, &target_a, &UnpackLimits::default()).unwrap_err();
    assert!(matches!(err, ExtensionsError::ZipPathTraversal { .. }));
    assert!(!target_a.exists());
    assert!(!dir.path().join("pwned.txt").exists());

    // Symlink escaping root is rejected and leaves no staging residue.
    let symlink_zip = build_zip_bytes(&[
        SyntheticZipEntry::file("manifest.json", sample_manifest_json(), false),
        SyntheticZipEntry::symlink("evil_link", "../../etc/passwd"),
    ])
    .unwrap();
    let target_b = dir.path().join("target_b");
    let err = unpack_zip_safe(&symlink_zip, &target_b, &UnpackLimits::default()).unwrap_err();
    assert!(matches!(
        err,
        ExtensionsError::ZipSymlinkRejected { ref target, .. } if target == "../../etc/passwd"
    ));
    assert!(!target_b.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn zip_enforces_unpacked_size_file_count_crc_and_preserves_existing_on_failure() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("ext_v1");

    // Pre-populate an existing unpacked version so we can prove failed swaps never corrupt it.
    let initial_zip = build_zip_bytes(&[SyntheticZipEntry::file(
        "manifest.json",
        sample_manifest_json(),
        true,
    )])
    .unwrap();
    unpack_zip_safe(&initial_zip, &target, &UnpackLimits::default()).unwrap();
    let original_manifest = fs::read_to_string(target.join("manifest.json")).unwrap();

    // 1. Highly compressible zip-bomb payload exceeding tiny max_unpacked_bytes limit.
    let big_payload = vec![b'A'; 64 * 1024];
    let bomb_zip = build_zip_bytes(&[
        SyntheticZipEntry::file("manifest.json", sample_manifest_json(), true),
        SyntheticZipEntry::file("blob.bin", big_payload, true),
    ])
    .unwrap();
    let strict_size_limits = UnpackLimits {
        max_unpacked_bytes: 2048,
        ..UnpackLimits::default()
    };
    let err = unpack_zip_safe(&bomb_zip, &target, &strict_size_limits).unwrap_err();
    assert!(matches!(
        err,
        ExtensionsError::ZipUnpackedSizeExceeded { limit: 2048 }
    ));
    // Existing directory is untouched and no staging directories remain!
    assert_eq!(
        fs::read_to_string(target.join("manifest.json")).unwrap(),
        original_manifest
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    // 2. File count cap exceeded.
    let many_files_zip = build_zip_bytes(&[
        SyntheticZipEntry::file("manifest.json", sample_manifest_json(), false),
        SyntheticZipEntry::file("a.js", b"1".to_vec(), false),
        SyntheticZipEntry::file("b.js", b"2".to_vec(), false),
        SyntheticZipEntry::file("c.js", b"3".to_vec(), false),
    ])
    .unwrap();
    let strict_count_limits = UnpackLimits {
        max_file_count: 3,
        ..UnpackLimits::default()
    };
    assert!(matches!(
        unpack_zip_safe(&many_files_zip, &target, &strict_count_limits),
        Err(ExtensionsError::ZipFileCountExceeded { limit: 3 })
    ));

    // 3. Corrupted CRC-32 detected and rejected without clobbering existing target.
    let mut bad_crc_zip = build_zip_bytes(&[SyntheticZipEntry::file(
        "manifest.json",
        sample_manifest_json(),
        false,
    )])
    .unwrap();
    // Flip a byte in the stored manifest.json contents (local header is 30 + 13 = 43 bytes).
    bad_crc_zip[45] ^= 0x01;
    assert!(matches!(
        unpack_zip_safe(&bad_crc_zip, &target, &UnpackLimits::default()),
        Err(ExtensionsError::ZipCrcMismatch { .. })
    ));
    assert_eq!(
        fs::read_to_string(target.join("manifest.json")).unwrap(),
        original_manifest
    );

    // 4. Forged small-header Deflate zip bomb (declares 16 bytes uncompressed, expands to 64 KiB).
    let mut forged_bomb = build_zip_bytes(&[SyntheticZipEntry::file(
        "manifest.json",
        vec![b'Z'; 64 * 1024],
        true,
    )])
    .unwrap();
    // Locate the Central Directory header signature `PK\x01\x02` and forge uncompressed_size = 16.
    let cd_pos = forged_bomb
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .expect("central dir header");
    forged_bomb[cd_pos + 24..cd_pos + 28].copy_from_slice(&16u32.to_le_bytes());
    let err = unpack_zip_safe(&forged_bomb, &target, &strict_size_limits).unwrap_err();
    assert!(matches!(
        err,
        ExtensionsError::ZipUnpackedSizeExceeded { limit: 2048 }
    ));
    assert_eq!(
        fs::read_to_string(target.join("manifest.json")).unwrap(),
        original_manifest
    );
}

#[test]
fn crx3_rsa_field2_proof_parses_real_spki_and_verifies_key_binding() {
    use base64::Engine as _;

    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let vault_manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace_root.join("fixtures/auth-probe/ext-vault-sim/manifest.json"))
            .unwrap(),
    )
    .unwrap();
    let rsa_spki = base64::engine::general_purpose::STANDARD
        .decode(vault_manifest["key"].as_str().unwrap().as_bytes())
        .unwrap();
    let crx_id = extension_id_to_crx_id("elgpfapolkelpdjbclojcmcphefljcek").unwrap();

    fn push_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    fn push_bytes(out: &mut Vec<u8>, field: u32, payload: &[u8]) {
        push_varint(out, (u64::from(field) << 3) | 2);
        push_varint(out, payload.len() as u64);
        out.extend_from_slice(payload);
    }

    let mut signed_data = Vec::new();
    push_bytes(&mut signed_data, 1, &crx_id);

    let mut rsa_proof = Vec::new();
    push_bytes(&mut rsa_proof, 1, &rsa_spki);
    push_bytes(&mut rsa_proof, 2, &[0x42; 256]); // syntactically sized dummy RSA-2048 signature

    let mut header = Vec::new();
    push_bytes(&mut header, 2, &rsa_proof); // field 2: sha256_with_rsa
    push_bytes(&mut header, 10000, &signed_data); // field 10000: signed_header_data

    let zip = build_zip_bytes(&[SyntheticZipEntry::file(
        "manifest.json",
        sample_manifest_json(),
        true,
    )])
    .unwrap();

    let mut crx = Vec::new();
    crx.extend_from_slice(CRX3_MAGIC);
    crx.extend_from_slice(&3u32.to_le_bytes());
    crx.extend_from_slice(&(header.len() as u32).to_le_bytes());
    crx.extend_from_slice(&header);
    crx.extend_from_slice(&zip);

    // Structural + key binding succeeds and produces the exact deterministic Chrome ID.
    let parsed = parse_crx3_with_mode(
        &crx,
        Some("elgpfapolkelpdjbclojcmcphefljcek"),
        1024 * 1024,
        Crx3VerifyMode::StructuralAndKeyBindingOnly,
    )
    .expect("structural RSA proof parse");
    assert_eq!(parsed.verification.rsa_proof_count, 1);
    assert_eq!(parsed.extension_id, "elgpfapolkelpdjbclojcmcphefljcek");

    // Strict verification extracts the real RSA-2048 SPKI cleanly and rejects the dummy signature.
    let err = parse_and_verify_crx3(&crx, None, 1024 * 1024).unwrap_err();
    match err {
        ExtensionsError::SignatureVerificationFailed { detail } => {
            assert!(
                detail.contains("RSA-PKCS1-SHA256"),
                "expected RSA signature mismatch after successful SPKI parse, got: {detail}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}
