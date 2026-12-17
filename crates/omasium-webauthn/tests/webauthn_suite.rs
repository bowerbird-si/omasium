//! Comprehensive test suite for `omasium-webauthn` (`BWB-1691`).
//!
//! Covers:
//! 1. W3C WebAuthn Level 3 JSON parsing & structural validation.
//! 2. Trusted browser-process origin, secure context, Public Suffix List `rpId`,
//!    IP-spoofing rejection, `Permissions-Policy`, and `clientDataJSON` + SHA-256.
//! 3. FIDO CTAP 2.2 §11.4 `FIDO:/...` CBOR + decimal chunk codec, real P-256
//!    keys, and real `rqrr` QR code decoding roundtrip with quiet-zone checks.
//! 4. Interactive GPUI Passkey Modal ceremony state machine over
//!    `MockAuthenticatorTransport` (USB register/sign-in, wrong PIN retry
//!    countdown -> valid PIN, PIN blocked, multi-account Account Chooser,
//!    Hybrid QR -> BLE -> phone confirm, `Esc` cancel -> `NotAllowedError`,
//!    `"Use Chromium dialog…"` fallback, timeout, abort).
//! 5. Human-only enforcement, automatic Private Step boundary, and zero secret
//!    leakage in `Debug` / `Display` formatting.
//! 6. Linux `/dev/hidraw*` (including Usage Page `0xF1D0`) & BlueZ diagnostics
//!    and document-start JS bridge shim generation.

use omasium_broker::CallerIdentity;
use omasium_webauthn::{
    ASSIGNED_TUNNEL_SERVER_DOMAINS, AuthenticatorTransport, Base64UrlBytes, BridgeReplyMessage,
    CTAPHID_CMD_CBOR, CableDerivedKeys, CableEphemeralKeyPair, CableOperationHint, CableQrPayload,
    CableQrSession, CeremonyContext, CeremonyPhase, DEFAULT_QUIET_ZONE, DiscoverableAccount,
    HybridCableTransport, HybridTransportStage, LinuxPasskeyPaths, MockAuthenticatorTransport,
    MockScenario, QrEccLevel, QrMatrix, QrSecret, SensitivePin, TransportCeremonyParams,
    TransportEvent, TransportKind, TrustedFrameContext, UsbHidTransport, WebAuthnBridgeConfig,
    WebAuthnCeremony, WebAuthnError, WebAuthnRequest, WebAuthnResponse,
    assigned_tunnel_server_domain, build_synthetic_assertion_response,
    check_linux_passkey_environment, check_linux_passkey_environment_at,
    decode_fido_decimal_chunks, decode_fido_qr_uri, encode_fido_decimal_chunks, encode_fido_qr_uri,
    packetize_ctaphid_message, reassemble_ctaphid_packets, report_descriptor_has_fido_usage_page,
    require_human_owner, sha256_bytes, validate_frame_and_request, validate_origin, validate_rp_id,
    webauthn_bridge_js, webauthn_bridge_js_with_config,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn sample_create_request_json(rp_id: Option<&str>) -> String {
    let rp_field = rp_id.map_or_else(
        || r#"{"name":"Example Corp"}"#.to_owned(),
        |id| format!(r#"{{"id":"{id}","name":"Example Corp"}}"#),
    );
    format!(
        r#"{{
            "rp": {rp_field},
            "user": {{
                "id": "dXNlci1pZC0xMjM0",
                "name": "alice@example.com",
                "displayName": "Alice Example"
            }},
            "challenge": "Y2hhbGxlbmdlLWJ5dGVzLTEyMzQ1Njc4OTA",
            "pubKeyCredParams": [
                {{ "type": "public-key", "alg": -7 }},
                {{ "type": "public-key", "alg": -257 }}
            ],
            "timeout": 45000,
            "excludeCredentials": [
                {{ "type": "public-key", "id": "ZXhjbHVkZWQtY3JlZC0x", "transports": ["usb", "nfc"] }}
            ],
            "authenticatorSelection": {{
                "authenticatorAttachment": "cross-platform",
                "residentKey": "preferred",
                "userVerification": "preferred"
            }},
            "hints": ["security-key", "hybrid"],
            "attestation": "none",
            "extensions": {{ "credProps": true, "minPinLength": true }}
        }}"#
    )
}

fn sample_get_request_json(rp_id: Option<&str>) -> String {
    let rp_line = rp_id.map_or_else(String::new, |id| format!(r#""rpId": "{id}","#));
    format!(
        r#"{{
            "challenge": "Z2V0LWNoYWxsZW5nZS0xMjM0NTY3ODkwMTI",
            {rp_line}
            "timeout": 30000,
            "allowCredentials": [
                {{ "type": "public-key", "id": "YWxsb3dlZC1jcmVkLTE", "transports": ["usb", "hybrid"] }}
            ],
            "userVerification": "required",
            "extensions": {{ "appid": "https://example.com/u2f-appid.json" }}
        }}"#
    )
}

// ---------------------------------------------------------------------------
// 1. W3C WebAuthn Level 3 Request Parsing
// ---------------------------------------------------------------------------

#[test]
fn parses_w3c_level3_create_and_get_json_and_rejects_invalid_inputs() {
    let create =
        WebAuthnRequest::from_create_json(&sample_create_request_json(Some("example.com")))
            .expect("valid create options JSON");
    assert!(create.is_create());
    assert_eq!(create.requested_rp_id(), Some("example.com"));
    assert_eq!(create.effective_timeout_ms(), 45_000);
    assert_eq!(create.challenge(), b"challenge-bytes-1234567890");

    let get = WebAuthnRequest::from_get_json(&sample_get_request_json(Some("example.com")))
        .expect("valid get options JSON");
    assert!(!get.is_create());
    assert_eq!(get.requested_rp_id(), Some("example.com"));
    assert_eq!(get.effective_timeout_ms(), 30_000);

    // Reject padded base64url (`=`) per W3C Level 3 JSON spec.
    let bad_b64 = Base64UrlBytes::from_base64url("YWJj=");
    assert!(matches!(bad_b64, Err(WebAuthnError::InvalidRequest { .. })));

    // Reject standard base64 `+` and `/`.
    assert!(Base64UrlBytes::from_base64url("ab+c/d").is_err());

    // Reject > 64-byte user.id per W3C WebAuthn §5.4.3.
    let huge_uid = Base64UrlBytes::new(vec![0xAB; 65]).to_base64url();
    let bad_user_json = format!(
        r#"{{
            "rp": {{ "name": "Example" }},
            "user": {{ "id": "{huge_uid}", "name": "alice", "displayName": "Alice" }},
            "challenge": "Y2hhbGxlbmdl",
            "pubKeyCredParams": [{{ "type": "public-key", "alg": -7 }}]
        }}"#
    );
    let err = WebAuthnRequest::from_create_json(&bad_user_json).unwrap_err();
    assert_eq!(err.dom_exception_name(), "TypeError");
}

// ---------------------------------------------------------------------------
// 2. Trusted Browser-Process Origin, PSL rpId, Permissions-Policy & clientDataJSON
// ---------------------------------------------------------------------------

#[test]
fn enforces_secure_contexts_and_loopback_rules() {
    // Allowed secure contexts
    let https = validate_origin("https://Login.GitHub.com:443/session", None).unwrap();
    assert_eq!(https.origin, "https://login.github.com");
    assert_eq!(https.host, "login.github.com");
    assert!(!https.cross_origin);

    let custom_port = validate_origin("https://app.example.com:8443/login", None).unwrap();
    assert_eq!(custom_port.origin, "https://app.example.com:8443");

    let localhost = validate_origin("http://localhost:3000/passkey", None).unwrap();
    assert_eq!(localhost.origin, "http://localhost:3000");
    assert!(localhost.is_loopback());

    let ipv4_loopback = validate_origin("http://127.0.0.1:8080/passkey", None).unwrap();
    assert_eq!(ipv4_loopback.origin, "http://127.0.0.1:8080");
    assert!(ipv4_loopback.is_ip_host());

    let ipv6_loopback = validate_origin("http://[::1]:8000/passkey", None).unwrap();
    assert_eq!(ipv6_loopback.origin, "http://[::1]:8000");
    assert!(ipv6_loopback.is_ip_host());

    // Rejected insecure origins
    for insecure in [
        "http://example.com/login",
        "http://192.168.1.50/login",
        "http://evil-localhost.com/login",
        "file:///home/user/test.html",
        "data:text/html,<h1>phish</h1>",
        "javascript:alert(1)",
    ] {
        let err = validate_origin(insecure, None).unwrap_err();
        assert_eq!(
            err.dom_exception_name(),
            "SecurityError",
            "expected SecurityError for {insecure}, got {err:?}"
        );
    }
}

#[test]
fn enforces_w3c_rpid_registrable_domain_suffix_and_rejects_psl_and_ip_spoofing() {
    // Valid subdomains & exact matches
    let sub_origin = validate_origin("https://login.accounts.example.com/auth", None).unwrap();
    assert_eq!(
        validate_rp_id(&sub_origin, None).unwrap(),
        "login.accounts.example.com"
    );
    assert_eq!(
        validate_rp_id(&sub_origin, Some("accounts.example.com")).unwrap(),
        "accounts.example.com"
    );
    assert_eq!(
        validate_rp_id(&sub_origin, Some("EXAMPLE.COM")).unwrap(),
        "example.com"
    );

    // Multi-label public suffix (`co.uk`) and private PSL (`github.io`)
    let uk_origin = validate_origin("https://auth.bank.co.uk/signin", None).unwrap();
    assert_eq!(
        validate_rp_id(&uk_origin, Some("bank.co.uk")).unwrap(),
        "bank.co.uk"
    );
    assert!(matches!(
        validate_rp_id(&uk_origin, Some("co.uk")),
        Err(WebAuthnError::PublicSuffixRpId { .. })
    ));

    let gh_pages = validate_origin("https://sub.alice.github.io/app", None).unwrap();
    assert_eq!(
        validate_rp_id(&gh_pages, Some("alice.github.io")).unwrap(),
        "alice.github.io"
    );
    assert!(matches!(
        validate_rp_id(&gh_pages, Some("github.io")),
        Err(WebAuthnError::PublicSuffixRpId { .. })
    ));
    assert!(matches!(
        validate_rp_id(&gh_pages, Some("bob.github.io")),
        Err(WebAuthnError::InvalidRpId { .. })
    ));

    // Top-level public suffix (`com`) MUST be rejected
    assert!(matches!(
        validate_rp_id(&sub_origin, Some("com")),
        Err(WebAuthnError::PublicSuffixRpId { .. })
    ));

    // Parent cannot claim child subdomain; sibling/partial-label spoofing rejected
    let root_origin = validate_origin("https://example.com/", None).unwrap();
    assert!(validate_rp_id(&root_origin, Some("sub.example.com")).is_err());
    assert!(validate_rp_id(&sub_origin, Some("other.example.com")).is_err());
    assert!(validate_rp_id(&sub_origin, Some("mple.com")).is_err());
    assert!(validate_rp_id(&sub_origin, Some("evil-example.com")).is_err());

    // Localhost rules
    let localhost = validate_origin("http://localhost:5173/", None).unwrap();
    assert_eq!(validate_rp_id(&localhost, None).unwrap(), "localhost");
    assert_eq!(
        validate_rp_id(&localhost, Some("localhost")).unwrap(),
        "localhost"
    );
    assert!(validate_rp_id(&localhost, Some("example.com")).is_err());
    assert!(validate_rp_id(&root_origin, Some("localhost")).is_err());

    // IP-address rpId spoofing (both domain claiming IP and IP origin claiming anything)
    for spoofed_rp in [
        "127.0.0.1",
        "192.168.1.1",
        "::1",
        "[::1]",
        "2130706433",
        "https://example.com",
        "example.com:443",
        "example.com/path",
        ".example.com",
    ] {
        let err = validate_rp_id(&root_origin, Some(spoofed_rp)).unwrap_err();
        assert_eq!(
            err.dom_exception_name(),
            "SecurityError",
            "expected SecurityError for rpId={spoofed_rp}"
        );
    }

    let ip_origin = validate_origin("http://127.0.0.1:8080/", None).unwrap();
    assert!(validate_rp_id(&ip_origin, None).is_err());
    assert!(validate_rp_id(&ip_origin, Some("127.0.0.1")).is_err());
    assert!(validate_rp_id(&ip_origin, Some("example.com")).is_err());
    assert!(validate_rp_id(&ip_origin, Some("localhost")).is_err());
}

#[test]
fn enforces_cross_origin_permissions_policy_and_builds_canonical_client_data_hash() {
    let get_req = WebAuthnRequest::from_get_json(&sample_get_request_json(Some("id.example.com")))
        .expect("valid get");
    let create_req =
        WebAuthnRequest::from_create_json(&sample_create_request_json(Some("id.example.com")))
            .expect("valid create");

    // Cross-origin iframe WITHOUT Permissions-Policy -> rejected!
    let blocked_iframe = TrustedFrameContext::iframe(
        "https://shop.partner.org/checkout",
        "https://id.example.com/embed",
        false,
        false,
    );
    let err_get = validate_frame_and_request(&blocked_iframe, &get_req).unwrap_err();
    assert!(matches!(
        err_get,
        WebAuthnError::CrossOriginNotAllowed {
            operation: "get",
            ..
        }
    ));
    assert_eq!(err_get.dom_exception_name(), "NotAllowedError");

    let err_create = validate_frame_and_request(&blocked_iframe, &create_req).unwrap_err();
    assert!(matches!(
        err_create,
        WebAuthnError::CrossOriginNotAllowed {
            operation: "create",
            ..
        }
    ));

    // Cross-origin iframe WITH Permissions-Policy allowed -> succeeds with crossOrigin=true
    let allowed_iframe = TrustedFrameContext::iframe(
        "https://shop.partner.org/checkout",
        "https://id.example.com/embed",
        false,
        true,
    );
    let (verified, client_data) =
        validate_frame_and_request(&allowed_iframe, &get_req).expect("allowed cross-origin get");
    assert_eq!(verified.rp_id, "id.example.com");
    assert_eq!(verified.origin.origin, "https://id.example.com");
    assert!(verified.origin.cross_origin);

    // Independently verify canonical clientDataJSON fields and SHA-256 digest
    let parsed_json: serde_json::Value =
        serde_json::from_slice(&client_data.json_bytes).expect("valid JSON");
    assert_eq!(parsed_json["type"], "webauthn.get");
    assert_eq!(
        parsed_json["challenge"],
        "Z2V0LWNoYWxsZW5nZS0xMjM0NTY3ODkwMTI"
    );
    assert_eq!(parsed_json["origin"], "https://id.example.com");
    assert_eq!(parsed_json["crossOrigin"], true);
    assert_eq!(parsed_json["topOrigin"], "https://shop.partner.org");

    let expected_hash: [u8; 32] = Sha256::digest(&client_data.json_bytes).into();
    assert_eq!(client_data.hash, expected_hash);
    assert_eq!(verified.rp_id_hash, sha256_bytes(b"id.example.com"));
}

// ---------------------------------------------------------------------------
// 3. FIDO CTAP 2.2 Hybrid/caBLE v2 CBOR + Decimal Codec & Real QR Decoding
// ---------------------------------------------------------------------------

#[test]
fn cable_v2_decimal_chunks_and_cbor_payload_roundtrip_strictly() {
    // Test every chunk remainder length 0..=6 (7..=20 bytes)
    for len in 1..=21 {
        let input: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
        let encoded = encode_fido_decimal_chunks(&input);
        assert!(encoded.bytes().all(|b| b.is_ascii_digit()));
        let decoded = decode_fido_decimal_chunks(&encoded).expect("roundtrip decode");
        assert_eq!(decoded, input, "mismatch for byte length {len}");
    }

    // Reject invalid decimal tails and overflowing 1-byte chunk (`256` > 255)
    assert!(decode_fido_decimal_chunks("").is_err());
    assert!(decode_fido_decimal_chunks("12").is_err());
    assert!(decode_fido_decimal_chunks("256").is_err());
    assert!(decode_fido_decimal_chunks("12a").is_err());

    // Tunnel server domains per CTAP 2.2 §11.4.5
    assert_eq!(ASSIGNED_TUNNEL_SERVER_DOMAINS.len(), 2);
    assert_eq!(assigned_tunnel_server_domain(0), Some("cable.ua5v.com"));
    assert_eq!(assigned_tunnel_server_domain(1), Some("cable.auth.com"));
    assert_eq!(assigned_tunnel_server_domain(2), None);

    // Full FIDO:/... URI encode & decode roundtrip for both "mc" and "ga"
    for hint in [
        CableOperationHint::MakeCredential,
        CableOperationHint::GetAssertion,
    ] {
        let session = CableQrSession::generate_at(hint, 1_797_514_851, false).unwrap();
        let uri = session.expose_fido_uri();
        assert!(uri.starts_with("FIDO:/"));
        let digits = uri.strip_prefix("FIDO:/").unwrap();
        assert!(!digits.is_empty());
        assert!(digits.bytes().all(|b| b.is_ascii_digit()));

        let decoded = decode_fido_qr_uri(uri).expect("decode FIDO URI");
        assert_eq!(decoded.public_key, session.payload().public_key);
        assert!(decoded.public_key[0] == 0x02 || decoded.public_key[0] == 0x03);
        assert_eq!(
            decoded.qr_secret.expose_bytes(),
            session.payload().qr_secret.expose_bytes()
        );
        assert_eq!(decoded.assigned_tunnel_server_domains, 2);
        assert_eq!(decoded.current_time_unix_secs, Some(1_797_514_851));
        assert!(!decoded.supports_linking);
        assert_eq!(decoded.operation_hint, hint);

        // Verify canonical CBOR integer map keys 0..=5
        let cbor_bytes = decoded.to_cbor_bytes().unwrap();
        let cbor_val: ciborium::Value = ciborium::from_reader(cbor_bytes.as_slice()).unwrap();
        let ciborium::Value::Map(entries) = cbor_val else {
            panic!("expected CBOR map");
        };
        let keys: Vec<i128> = entries
            .iter()
            .map(|(k, _)| match k {
                ciborium::Value::Integer(i) => i128::from(*i),
                _ => panic!("expected integer CBOR key"),
            })
            .collect();
        assert_eq!(keys, vec![0, 1, 2, 3, 4, 5]);
    }
}

#[test]
fn qr_matrix_has_quiet_zone_and_decodes_cleanly_back_to_exact_fido_uri() {
    let session =
        CableQrSession::generate_at(CableOperationHint::GetAssertion, 1_797_520_000, false)
            .unwrap();
    let expected_uri = session.expose_fido_uri();
    let matrix = session.to_qr_matrix().expect("encode FIDO QR matrix");

    assert!(matrix.has_valid_structure());
    assert_eq!(matrix.quiet_zone, DEFAULT_QUIET_ZONE);
    assert_eq!(matrix.modules.len(), matrix.size * matrix.size);
    assert_eq!(
        matrix.size_with_quiet_zone(),
        matrix.size + 2 * DEFAULT_QUIET_ZONE
    );

    // Every single pixel in the 4-module quiet zone border MUST be light (`false`).
    let total = matrix.size_with_quiet_zone();
    for y in 0..total {
        for x in 0..total {
            let in_border = x < DEFAULT_QUIET_ZONE
                || y < DEFAULT_QUIET_ZONE
                || x >= DEFAULT_QUIET_ZONE + matrix.size
                || y >= DEFAULT_QUIET_ZONE + matrix.size;
            if in_border {
                assert!(
                    !matrix.get_with_quiet_zone(x, y),
                    "quiet zone pixel ({x}, {y}) must be light"
                );
            }
        }
    }

    // Verify run-length horizontal spans match the raw module matrix 1:1.
    let runs = matrix.dark_module_runs(false);
    let mut reconstructed = vec![false; matrix.size * matrix.size];
    for run in runs {
        for dx in 0..run.width {
            reconstructed[run.y * matrix.size + (run.x + dx)] = true;
        }
    }
    assert_eq!(reconstructed, matrix.modules);

    // 1) Direct ISO/IEC 18004 grid decode with `rqrr::SimpleGrid`
    let grid = rqrr::Grid::new(rqrr::SimpleGrid::from_func(matrix.size, |x, y| {
        matrix.get(x, y)
    }));
    let (_meta, direct_decoded) = grid.decode().expect("rqrr direct grid decode");
    assert_eq!(direct_decoded, expected_uri);

    // 2) Full rasterized camera-style scan with quiet zone via `rqrr::PreparedImage`
    let scale = 4usize;
    let img_dim = total * scale;
    let mut prepared = rqrr::PreparedImage::prepare_from_bitmap(img_dim, img_dim, |x, y| {
        matrix.get_with_quiet_zone(x / scale, y / scale)
    });
    let grids = prepared.detect_grids();
    assert_eq!(grids.len(), 1, "expected exactly one detected QR code");
    let (_meta, scanned_decoded) = grids[0].decode().expect("rqrr bitmap scan decode");
    assert_eq!(scanned_decoded, expected_uri);

    // Confirm scanned string decodes back into the exact CTAP 2.2 payload!
    let roundtripped_payload = decode_fido_qr_uri(&scanned_decoded).unwrap();
    assert_eq!(
        roundtripped_payload.operation_hint,
        CableOperationHint::GetAssertion
    );
    assert_eq!(
        roundtripped_payload.public_key,
        session.payload().public_key
    );

    // Also test higher ECC level encoding works cleanly
    let med = QrMatrix::encode_fido_uri_with_ecc(expected_uri, QrEccLevel::Medium).unwrap();
    assert!(med.has_valid_structure());
    let med_grid = rqrr::Grid::new(rqrr::SimpleGrid::from_func(med.size, |x, y| med.get(x, y)));
    assert_eq!(med_grid.decode().unwrap().1, expected_uri);
}

// ---------------------------------------------------------------------------
// 4. Interactive GPUI Passkey Modal Ceremony State Machine
// ---------------------------------------------------------------------------

#[test]
fn ceremony_usb_register_and_sign_in_complete_and_cancel_sibling_hybrid() {
    let create_req =
        WebAuthnRequest::from_create_json(&sample_create_request_json(Some("github.com"))).unwrap();
    let cred_id = Base64UrlBytes::new(b"usb-registered-cred-01".to_vec());
    let (usb, usb_audit) =
        MockAuthenticatorTransport::usb_touch_complete("YubiKey 5C NFC", cred_id.clone(), None);
    let (hybrid, hybrid_audit) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);

    let ctx = CeremonyContext::owner_top_level("Main", "https://github.com/settings/passkeys")
        .with_timestamp_unix_secs(1_797_520_100);
    let mut ceremony =
        WebAuthnCeremony::start(ctx, create_req, Some(Box::new(usb)), Some(Box::new(hybrid)))
            .expect("start ceremony");

    // Starts in ChoosingTransport showing live Hybrid QR + concurrent USB listener
    let vm = ceremony.modal_view_model();
    assert_eq!(vm.header_title, "Create passkey");
    assert_eq!(vm.rp_id, "github.com");
    assert_eq!(vm.profile_name, "Main");
    assert!(vm.boundary.suspend_external_sessions);
    assert!(vm.boundary.is_human_only);
    assert!(vm.boundary.private_step_active);
    match vm.phase {
        CeremonyPhase::ChoosingTransport {
            qr, usb_listening, ..
        } => {
            assert!(*usb_listening);
            assert_eq!(qr.operation_hint, CableOperationHint::MakeCredential);
            assert!(qr.qr_matrix.has_valid_structure());
        }
        other => panic!("expected ChoosingTransport, got {other:?}"),
    }
    assert!(usb_audit.lock().unwrap().started);
    assert!(hybrid_audit.lock().unwrap().started);

    // Step 1: USB touch prompt
    assert_eq!(
        ceremony.poll(),
        &CeremonyPhase::UsbTouchRequired {
            device_name: Some("YubiKey 5C NFC".to_owned())
        }
    );

    // Step 2: Completed registration
    let completed = ceremony.poll().clone();
    match completed {
        CeremonyPhase::Completed(WebAuthnResponse::Registration(reg)) => {
            assert_eq!(reg.raw_id, cred_id);
            assert_eq!(reg.id, cred_id.to_base64url());
            assert_eq!(reg.cred_type, "public-key");
            let cd: serde_json::Value =
                serde_json::from_slice(reg.response.client_data_json.as_bytes()).unwrap();
            assert_eq!(cd["type"], "webauthn.create");
            assert_eq!(cd["origin"], "https://github.com");
        }
        other => panic!("expected Completed(Registration), got {other:?}"),
    }

    // Sibling Hybrid transport MUST have been cancelled cleanly!
    assert!(hybrid_audit.lock().unwrap().cancelled);
    assert!(matches!(
        ceremony.to_bridge_reply(),
        Some(BridgeReplyMessage::Complete {
            credential: WebAuthnResponse::Registration(_)
        })
    ));
}

#[test]
fn ceremony_pin_retry_countdown_then_valid_pin_succeeds_and_pin_blocked_fails() {
    let get_req =
        WebAuthnRequest::from_get_json(&sample_get_request_json(Some("example.com"))).unwrap();
    let cred_id = Base64UrlBytes::new(b"pin-protected-cred".to_vec());
    let (usb, usb_audit) = MockAuthenticatorTransport::usb_pin_challenge(
        "YubiKey 5 Nano",
        SensitivePin::new("246810"),
        3,
        4,
        cred_id.clone(),
        Some(Base64UrlBytes::new(b"uid-42".to_vec())),
    );
    let (hybrid, _hybrid_audit) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);

    let ctx = CeremonyContext::owner_top_level("Studio", "https://app.example.com/login");
    let mut ceremony =
        WebAuthnCeremony::start(ctx, get_req, Some(Box::new(usb)), Some(Box::new(hybrid)))
            .expect("start PIN ceremony");

    // Enter PinRequired
    assert_eq!(
        ceremony.poll(),
        &CeremonyPhase::PinRequired {
            retries_remaining: Some(3),
            last_error: None,
            min_pin_length: 4,
        }
    );

    // Too-short PIN caught locally without burning a hardware retry!
    let phase = ceremony.submit_pin(SensitivePin::new("12")).unwrap();
    assert!(matches!(
        phase,
        CeremonyPhase::PinRequired {
            retries_remaining: Some(3),
            last_error: Some(_),
            min_pin_length: 4,
        }
    ));
    assert_eq!(usb_audit.lock().unwrap().pin_attempts, 0);

    // Wrong PIN #1 -> retries decrement 3 -> 2
    let phase = ceremony.submit_pin(SensitivePin::new("0000")).unwrap();
    assert_eq!(
        phase,
        &CeremonyPhase::PinRequired {
            retries_remaining: Some(2),
            last_error: Some("Incorrect PIN (2 attempts remaining)".to_owned()),
            min_pin_length: 4,
        }
    );

    // Wrong PIN #2 -> retries decrement 2 -> 1
    let phase = ceremony.submit_pin(SensitivePin::new("9999")).unwrap();
    assert_eq!(
        phase,
        &CeremonyPhase::PinRequired {
            retries_remaining: Some(1),
            last_error: Some("Incorrect PIN (1 attempt remaining)".to_owned()),
            min_pin_length: 4,
        }
    );

    // Valid PIN -> advances to UsbTouchRequired -> Completed
    assert_eq!(
        ceremony.submit_pin(SensitivePin::new("246810")).unwrap(),
        &CeremonyPhase::UsbTouchRequired {
            device_name: Some("YubiKey 5 Nano".to_owned())
        }
    );
    match ceremony.poll() {
        CeremonyPhase::Completed(WebAuthnResponse::Assertion(assertion)) => {
            assert_eq!(assertion.raw_id, cred_id);
            assert_eq!(
                assertion.response.user_handle,
                Some(Base64UrlBytes::new(b"uid-42".to_vec()))
            );
        }
        other => panic!("expected Completed(Assertion), got {other:?}"),
    }

    // Separate test: exhausting PIN retries -> PinBlocked
    let get_req_2 =
        WebAuthnRequest::from_get_json(&sample_get_request_json(Some("example.com"))).unwrap();
    let (usb2, _) = MockAuthenticatorTransport::usb_pin_challenge(
        "SoloKey",
        SensitivePin::new("7777"),
        1,
        4,
        cred_id,
        None,
    );
    let mut blocked = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/"),
        get_req_2,
        Some(Box::new(usb2)),
        None,
    )
    .unwrap();
    blocked.poll();
    let end = blocked.submit_pin(SensitivePin::new("1111")).unwrap();
    assert_eq!(end, &CeremonyPhase::Failed(WebAuthnError::PinBlocked));
    assert_eq!(
        blocked.to_bridge_reply(),
        Some(BridgeReplyMessage::Error {
            name: "NotAllowedError".to_owned(),
            message: WebAuthnError::PinBlocked.to_string(),
        })
    );
}

#[test]
fn ceremony_multi_account_discoverable_credential_picker() {
    let accounts = vec![
        DiscoverableAccount {
            credential_id: Base64UrlBytes::new(b"cred-alice".to_vec()),
            user_id: Base64UrlBytes::new(b"uid-alice".to_vec()),
            user_name: "alice@example.com".to_owned(),
            display_name: Some("Alice Personal".to_owned()),
            rp_id: "example.com".to_owned(),
        },
        DiscoverableAccount {
            credential_id: Base64UrlBytes::new(b"cred-work".to_vec()),
            user_id: Base64UrlBytes::new(b"uid-work".to_vec()),
            user_name: "alice.work@example.com".to_owned(),
            display_name: Some("Alice Work".to_owned()),
            rp_id: "example.com".to_owned(),
        },
    ];

    let get_req =
        WebAuthnRequest::from_get_json(&sample_get_request_json(Some("example.com"))).unwrap();
    let (usb, usb_audit) =
        MockAuthenticatorTransport::usb_account_chooser("YubiKey 5", accounts.clone());
    let mut ceremony = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/login"),
        get_req,
        Some(Box::new(usb)),
        None,
    )
    .unwrap();

    assert!(matches!(
        ceremony.poll(),
        CeremonyPhase::UsbTouchRequired { .. }
    ));
    assert_eq!(
        ceremony.poll(),
        &CeremonyPhase::AccountSelection {
            accounts: accounts.clone()
        }
    );

    // Selecting an unoffered credential ID is rejected
    assert!(matches!(
        ceremony.select_account(&Base64UrlBytes::new(b"unknown".to_vec())),
        Err(WebAuthnError::InvalidState { .. })
    ));

    // Select the second account (`alice.work@example.com`)
    let chosen_id = accounts[1].credential_id.clone();
    let final_phase = ceremony.select_account(&chosen_id).unwrap().clone();
    match final_phase {
        CeremonyPhase::Completed(WebAuthnResponse::Assertion(assertion)) => {
            assert_eq!(assertion.raw_id, chosen_id);
            assert_eq!(
                assertion.response.user_handle,
                Some(accounts[1].user_id.clone())
            );
        }
        other => panic!("expected Completed(Assertion), got {other:?}"),
    }
    assert_eq!(
        usb_audit.lock().unwrap().selected_credential_id,
        Some(chosen_id)
    );
}

#[test]
fn ceremony_hybrid_phone_qr_scan_connecting_confirm_and_complete() {
    let get_req =
        WebAuthnRequest::from_get_json(&sample_get_request_json(Some("github.com"))).unwrap();
    let cred_id = Base64UrlBytes::new(b"phone-passkey-99".to_vec());
    let (usb, usb_audit) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
    let (hybrid, hybrid_audit) = MockAuthenticatorTransport::hybrid_phone_confirm(
        cred_id.clone(),
        Some(Base64UrlBytes::new(b"phone-user".to_vec())),
    );

    let mut ceremony = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://github.com/login"),
        get_req,
        Some(Box::new(usb)),
        Some(Box::new(hybrid)),
    )
    .unwrap();

    assert_eq!(
        ceremony.modal_view_model().header_title,
        "Sign in with passkey"
    );
    assert!(matches!(
        ceremony.phase(),
        CeremonyPhase::ChoosingTransport { .. }
    ));

    // Phone scans QR -> BLE connecting -> confirm on phone -> Completed!
    assert_eq!(ceremony.poll(), &CeremonyPhase::HybridConnecting);
    assert_eq!(
        ceremony.poll(),
        &CeremonyPhase::HybridAwaitingPhoneConfirmation
    );
    match ceremony.poll() {
        CeremonyPhase::Completed(WebAuthnResponse::Assertion(assertion)) => {
            assert_eq!(assertion.raw_id, cred_id);
        }
        other => panic!("expected Completed(Assertion), got {other:?}"),
    }

    assert!(hybrid_audit.lock().unwrap().started);
    // Competing USB listener MUST be cancelled once Hybrid wins!
    assert!(usb_audit.lock().unwrap().cancelled);
}

#[test]
fn ceremony_esc_cancel_fallback_timeout_and_abort() {
    // 1. User Esc cancel -> NotAllowedError & cancels both transports
    let req = WebAuthnRequest::from_get_json(&sample_get_request_json(None)).unwrap();
    let (usb, usb_audit) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
    let (hybrid, hybrid_audit) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
    let mut ceremony = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/"),
        req,
        Some(Box::new(usb)),
        Some(Box::new(hybrid)),
    )
    .unwrap();

    assert_eq!(ceremony.cancel(), &CeremonyPhase::Cancelled);
    assert!(usb_audit.lock().unwrap().cancelled);
    assert!(hybrid_audit.lock().unwrap().cancelled);
    assert_eq!(
        ceremony.to_bridge_reply(),
        Some(BridgeReplyMessage::Error {
            name: "NotAllowedError".to_owned(),
            message: WebAuthnError::Cancelled.to_string(),
        })
    );

    // 2. Explicit "Use Chromium dialog…" fallback escape hatch
    let req2 = WebAuthnRequest::from_get_json(&sample_get_request_json(None)).unwrap();
    let (usb2, usb2_audit) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
    let (hybrid2, hybrid2_audit) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
    let mut ceremony2 = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/"),
        req2,
        Some(Box::new(usb2)),
        Some(Box::new(hybrid2)),
    )
    .unwrap();

    assert!(ceremony2.modal_view_model().can_fallback_to_chromium);
    assert_eq!(
        ceremony2.request_chromium_fallback(),
        &CeremonyPhase::FallbackToChromium
    );
    assert!(!ceremony2.modal_view_model().can_fallback_to_chromium);
    assert!(usb2_audit.lock().unwrap().cancelled);
    assert!(hybrid2_audit.lock().unwrap().cancelled);
    assert_eq!(
        ceremony2.to_bridge_reply(),
        Some(BridgeReplyMessage::FallbackChromium)
    );

    // 3. Timeout -> NotAllowedError; AbortSignal -> AbortError
    let req3 = WebAuthnRequest::from_get_json(&sample_get_request_json(None)).unwrap();
    let (t_timeout, _) = MockAuthenticatorTransport::scripted(
        TransportKind::UsbHid,
        [TransportEvent::Failed(WebAuthnError::Timeout)],
    );
    let mut c3 = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/"),
        req3,
        Some(Box::new(t_timeout)),
        None,
    )
    .unwrap();
    assert_eq!(c3.poll(), &CeremonyPhase::Failed(WebAuthnError::Timeout));
    assert_eq!(
        c3.to_bridge_reply(),
        Some(BridgeReplyMessage::Error {
            name: "NotAllowedError".to_owned(),
            message: WebAuthnError::Timeout.to_string(),
        })
    );

    let req4 = WebAuthnRequest::from_get_json(&sample_get_request_json(None)).unwrap();
    let mut c4 = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/"),
        req4,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        c4.abort_by_signal(),
        &CeremonyPhase::Failed(WebAuthnError::Aborted)
    );
    assert_eq!(
        c4.to_bridge_reply(),
        Some(BridgeReplyMessage::Error {
            name: "AbortError".to_owned(),
            message: WebAuthnError::Aborted.to_string(),
        })
    );
}

// ---------------------------------------------------------------------------
// 5. Human-Only Authority, Private Step Boundary & Zero Secret Debug Redaction
// ---------------------------------------------------------------------------

#[test]
fn rejects_non_human_agent_callers_and_enforces_private_step_boundary() {
    let non_human_callers = [
        CallerIdentity::ExternalClient {
            session_id: "sess-1".to_owned(),
            client_id: "claude-agent".to_owned(),
        },
        CallerIdentity::OrganizeGrant {
            grant_id: "grant-1".to_owned(),
            label: "tab-organizer".to_owned(),
        },
        CallerIdentity::Loan {
            loan_id: "loan-1".to_owned(),
        },
    ];

    for caller in non_human_callers {
        assert!(matches!(
            require_human_owner(&caller),
            Err(WebAuthnError::HumanOnlyRequired { .. })
        ));
        let req = WebAuthnRequest::from_get_json(&sample_get_request_json(None)).unwrap();
        let ctx = CeremonyContext::owner_top_level("Main", "https://github.com/login")
            .with_caller(caller);
        let err = WebAuthnCeremony::start(ctx, req, None, None).unwrap_err();
        assert!(matches!(err, WebAuthnError::HumanOnlyRequired { .. }));
        assert_eq!(err.dom_exception_name(), "NotAllowedError");
    }

    // Active ceremony suspends external sessions and refuses early resume until terminal
    let req = WebAuthnRequest::from_get_json(&sample_get_request_json(None)).unwrap();
    let mut ceremony = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://github.com/login"),
        req,
        None,
        None,
    )
    .unwrap();
    assert!(ceremony.boundary().suspend_external_sessions);
    assert!(ceremony.boundary().is_human_only);
    assert!(ceremony.boundary().private_step_active);
    assert!(ceremony.acknowledge_private_step_resume().is_err());

    // Even after cancelling, Private Step stays active until human explicitly resumes
    ceremony.cancel();
    assert!(ceremony.boundary().private_step_active);
    ceremony.acknowledge_private_step_resume().unwrap();
    assert!(!ceremony.boundary().private_step_active);
    assert!(!ceremony.boundary().suspend_external_sessions);
}

#[test]
fn debug_and_display_redact_pins_qr_secrets_and_private_keys() {
    let raw_pin = "847291-SUPER-SECRET-PIN";
    let pin = SensitivePin::new(raw_pin);
    assert!(!format!("{pin:?}").contains(raw_pin));
    assert!(!format!("{pin}").contains(raw_pin));
    assert!(format!("{pin:?}").contains("REDACTED"));

    let secret_bytes: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        0x42,
    ];
    let qr_secret = QrSecret::from_bytes(secret_bytes);
    assert!(!format!("{qr_secret:?}").contains("17")); // 0x11
    assert!(!format!("{qr_secret:?}").contains("221")); // 0xDD
    assert!(format!("{qr_secret:?}").contains("REDACTED"));
    assert_eq!(format!("{qr_secret}"), "[REDACTED]");

    let keypair = CableEphemeralKeyPair::generate().unwrap();
    let derived = CableDerivedKeys::derive_from_qr_secret(&qr_secret).unwrap();
    let payload = CableQrPayload {
        public_key: *keypair.compressed_public_key(),
        qr_secret: qr_secret.clone(),
        assigned_tunnel_server_domains: 2,
        current_time_unix_secs: Some(1_797_520_000),
        supports_linking: false,
        operation_hint: CableOperationHint::GetAssertion,
    };
    let uri = encode_fido_qr_uri(&payload).unwrap();
    let uri_digits = uri.strip_prefix("FIDO:/").unwrap();

    assert!(format!("{keypair:?}").contains("REDACTED"));
    assert!(format!("{derived:?}").contains("REDACTED"));
    assert!(format!("{payload:?}").contains("REDACTED"));
    assert!(!format!("{payload:?}").contains("221"));

    // Full ceremony + mock transport + view model Debug output MUST NEVER contain PIN or raw FIDO digits
    let req =
        WebAuthnRequest::from_get_json(&sample_get_request_json(Some("example.com"))).unwrap();
    let (mock_usb, _) = MockAuthenticatorTransport::usb_pin_challenge(
        "YubiKey",
        SensitivePin::new(raw_pin),
        8,
        4,
        Base64UrlBytes::new(b"cred".to_vec()),
        None,
    );
    let mock_debug = format!("{mock_usb:?}");
    assert!(!mock_debug.contains(raw_pin));
    assert!(mock_debug.contains("REDACTED"));

    let ceremony = WebAuthnCeremony::start(
        CeremonyContext::owner_top_level("Main", "https://example.com/login"),
        req,
        Some(Box::new(mock_usb)),
        None,
    )
    .unwrap();
    let live_uri_digits = ceremony
        .cable_session()
        .expose_fido_uri()
        .strip_prefix("FIDO:/")
        .unwrap();
    let ceremony_debug = format!("{ceremony:?}");
    let vm_debug = format!("{:?}", ceremony.modal_view_model());
    let session_debug = format!("{:?}", ceremony.cable_session());

    for blob in [&ceremony_debug, &vm_debug, &session_debug] {
        assert!(
            !blob.contains(raw_pin),
            "PIN leaked in debug output: {blob}"
        );
        assert!(
            !blob.contains(live_uri_digits),
            "live FIDO URI secret digits leaked in debug output: {blob}"
        );
        assert!(
            !blob.contains(uri_digits),
            "payload FIDO URI digits leaked in debug output: {blob}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Linux hidraw/BlueZ Diagnostics, CTAPHID Framing & JS Bridge Shim
// ---------------------------------------------------------------------------

#[test]
fn linux_diagnostics_detects_fido_hidraw_permissions_and_bluez_remediations() {
    // HID report descriptor Usage Page `0xF1D0` check
    let fido_desc = [0x06, 0xD0, 0xF1, 0x09, 0x01, 0xA1, 0x01, 0xC0];
    let keyboard_desc = [0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0xC0];
    assert!(report_descriptor_has_fido_usage_page(&fido_desc));
    assert!(!report_descriptor_has_fido_usage_page(&keyboard_desc));

    let tmp = tempfile::tempdir().unwrap();
    let dev_dir = tmp.path().join("dev");
    let sys_hidraw = tmp.path().join("sys/class/hidraw");
    let sys_bt = tmp.path().join("sys/class/bluetooth");
    let dbus_sock = tmp.path().join("run/dbus/system_bus_socket");
    let proc_dir = tmp.path().join("proc");

    fs::create_dir_all(&dev_dir).unwrap();
    fs::create_dir_all(sys_hidraw.join("hidraw0/device")).unwrap();
    fs::create_dir_all(sys_bt.join("hci0")).unwrap();
    fs::create_dir_all(dbus_sock.parent().unwrap()).unwrap();
    fs::create_dir_all(proc_dir.join("421")).unwrap();

    // Create accessible FIDO key + healthy BlueZ
    let hid0 = dev_dir.join("hidraw0");
    fs::write(&hid0, b"").unwrap();
    fs::set_permissions(&hid0, fs::Permissions::from_mode(0o660)).unwrap();
    fs::write(
        sys_hidraw.join("hidraw0/device/uevent"),
        "HID_NAME=Yubico YubiKey FIDO+CCID\n",
    )
    .unwrap();
    fs::write(
        sys_hidraw.join("hidraw0/device/report_descriptor"),
        fido_desc,
    )
    .unwrap();
    fs::write(sys_bt.join("hci0/address"), "F4:D4:88:7C:CA:85\n").unwrap();
    fs::write(&dbus_sock, b"").unwrap();
    fs::write(proc_dir.join("421/comm"), "bluetoothd\n").unwrap();

    let paths = LinuxPasskeyPaths {
        dev_dir: dev_dir.clone(),
        sys_hidraw_dir: sys_hidraw.clone(),
        sys_bluetooth_dir: sys_bt.clone(),
        dbus_system_socket: dbus_sock.clone(),
        proc_dir: proc_dir.clone(),
    };

    let healthy = check_linux_passkey_environment_at(&paths);
    assert!(healthy.fido_hidraw_present);
    assert!(healthy.fido_hidraw_accessible);
    assert!(healthy.hybrid_bluetooth_ready);
    assert!(healthy.usb_remediation.is_none());
    assert!(healthy.bluetooth_remediation.is_none());
    assert!(healthy.modal_footer_notice().is_none());

    // Simulate bluetoothd stopped -> actionable Arch/Omarchy Bluetooth remediation
    fs::write(proc_dir.join("421/comm"), "systemd\n").unwrap();
    let bt_off = check_linux_passkey_environment_at(&paths);
    assert!(!bt_off.hybrid_bluetooth_ready);
    assert!(
        bt_off
            .bluetooth_remediation
            .as_deref()
            .unwrap()
            .contains("systemctl enable --now bluetooth")
    );
    assert!(bt_off.modal_footer_notice().is_some());

    // Simulate unreadable FIDO hidraw node (`0o000`) -> actionable libfido2 udev remediation
    fs::set_permissions(&hid0, fs::Permissions::from_mode(0o000)).unwrap();
    let perm_denied = check_linux_passkey_environment_at(&paths);
    // Restore perms so TempDir cleanup always succeeds cleanly
    fs::set_permissions(&hid0, fs::Permissions::from_mode(0o600)).unwrap();

    assert!(perm_denied.fido_hidraw_present);
    assert!(!perm_denied.fido_hidraw_accessible);
    assert!(perm_denied.hidraw_permission_issue);
    assert!(
        perm_denied
            .usb_remediation
            .as_deref()
            .unwrap()
            .contains("libfido2")
    );
    assert!(
        perm_denied
            .modal_footer_notice()
            .as_deref()
            .unwrap()
            .contains("libfido2")
    );
}

#[test]
fn ctaphid_multi_packet_framing_and_js_bridge_shim() {
    // Multi-packet CTAPHID CBOR message (> 57 bytes -> init + 2 continuation packets)
    let payload: Vec<u8> = (0..150u8).collect();
    let cid = 0x0102_0304;
    let packets = packetize_ctaphid_message(cid, CTAPHID_CMD_CBOR, &payload).unwrap();
    assert_eq!(packets.len(), 3);
    let (out_cid, out_cmd, out_payload) = reassemble_ctaphid_packets(&packets).unwrap();
    assert_eq!(out_cid, cid);
    assert_eq!(out_cmd, CTAPHID_CMD_CBOR);
    assert_eq!(out_payload, payload);

    // Document-start V8/JS shim checks
    let js = webauthn_bridge_js();
    assert!(js.contains("CredentialsContainer"));
    assert!(js.contains("__omasiumWebAuthnBridge"));
    assert!(js.contains("!options.publicKey"));
    assert!(js.contains("fallback_chromium"));
    assert!(js.contains("AbortError"));

    // Custom config & injection guard
    let custom = webauthn_bridge_js_with_config(&WebAuthnBridgeConfig {
        bridge_global: "__customBridge".to_owned(),
        allow_chromium_fallback: false,
    })
    .unwrap();
    assert!(custom.contains(r#"const BRIDGE_GLOBAL = "__customBridge";"#));
    assert!(custom.contains("const ALLOW_CHROMIUM_FALLBACK = false;"));

    assert!(
        webauthn_bridge_js_with_config(&WebAuthnBridgeConfig {
            bridge_global: "bad;alert(1)".to_owned(),
            allow_chromium_fallback: true,
        })
        .is_err()
    );
}

#[test]
fn mock_scenario_debug_redacts_pin() {
    let scenario = MockScenario::UsbPinChallenge {
        device_name: "YubiKey".to_owned(),
        expected_pin: SensitivePin::new("SECRET9999"),
        retries_remaining: 5,
        min_pin_length: 4,
        credential_id: Base64UrlBytes::new(b"id".to_vec()),
        user_handle: None,
    };
    let dbg = format!("{scenario:?}");
    assert!(!dbg.contains("SECRET9999"));
    assert!(dbg.contains("REDACTED"));
}

#[test]
fn concrete_usb_hid_and_hybrid_cable_transports_and_hkdf_derivation() {
    let tmp = tempfile::tempdir().unwrap();
    let dev_dir = tmp.path().join("dev");
    let sys_hidraw = tmp.path().join("sys/class/hidraw");
    let sys_bt = tmp.path().join("sys/class/bluetooth");
    let dbus_sock = tmp.path().join("run/dbus/system_bus_socket");
    let proc_dir = tmp.path().join("proc");

    fs::create_dir_all(&dev_dir).unwrap();
    fs::create_dir_all(sys_hidraw.join("hidraw1/device")).unwrap();
    fs::create_dir_all(sys_bt.join("hci0")).unwrap();
    fs::create_dir_all(dbus_sock.parent().unwrap()).unwrap();
    fs::create_dir_all(proc_dir.join("999")).unwrap();
    fs::write(&dbus_sock, b"").unwrap();
    fs::write(proc_dir.join("999/comm"), "bluetoothd\n").unwrap();

    let paths = LinuxPasskeyPaths {
        dev_dir: dev_dir.clone(),
        sys_hidraw_dir: sys_hidraw.clone(),
        sys_bluetooth_dir: sys_bt,
        dbus_system_socket: dbus_sock,
        proc_dir,
    };

    let req =
        WebAuthnRequest::from_get_json(&sample_get_request_json(Some("example.com"))).unwrap();
    let frame = TrustedFrameContext::top_level("https://example.com/login");
    let (verified, client_data) = validate_frame_and_request(&frame, &req).unwrap();
    let session =
        CableQrSession::generate_at(CableOperationHint::GetAssertion, 1_797_520_999, false)
            .unwrap();
    let params = TransportCeremonyParams {
        ceremony_id: "c-live-1".to_owned(),
        profile_name: "Main".to_owned(),
        rp_id: verified.rp_id,
        rp_id_hash: verified.rp_id_hash,
        origin: verified.origin,
        client_data,
        request: req,
        cable_payload: Some(session.payload().clone()),
    };

    // UsbHidTransport: starts with no FIDO device, then detects hot-plugged FIDO key
    let mut usb = UsbHidTransport::with_paths(paths.clone());
    assert_eq!(usb.kind(), TransportKind::UsbHid);
    usb.start(&params).unwrap();
    assert!(usb.poll_event().is_none());

    let hid1 = dev_dir.join("hidraw1");
    fs::write(&hid1, b"").unwrap();
    fs::set_permissions(&hid1, fs::Permissions::from_mode(0o660)).unwrap();
    fs::write(
        sys_hidraw.join("hidraw1/device/uevent"),
        "HID_NAME=SoloKey 2\n",
    )
    .unwrap();
    fs::write(
        sys_hidraw.join("hidraw1/device/report_descriptor"),
        [0x06, 0xD0, 0xF1, 0x09, 0x01, 0xC0],
    )
    .unwrap();
    usb.rescan_devices();
    assert_eq!(usb.active_device_name(), Some("SoloKey 2"));
    assert_eq!(
        usb.poll_event(),
        Some(TransportEvent::UsbDeviceDetected {
            device_name: "SoloKey 2".to_owned()
        })
    );
    assert_eq!(
        usb.poll_event(),
        Some(TransportEvent::UsbTouchRequired {
            device_name: Some("SoloKey 2".to_owned())
        })
    );
    usb.cancel();
    assert!(usb.is_cancelled());

    // HybridCableTransport: BLE advert -> tunnel -> response progression
    let mut hybrid = HybridCableTransport::with_paths(paths);
    assert_eq!(hybrid.kind(), TransportKind::HybridCable);
    hybrid.start(&params).unwrap();
    assert!(hybrid.is_bluez_ready());
    assert_eq!(hybrid.stage(), HybridTransportStage::AwaitingQrScan);
    hybrid.on_ble_advert_matched();
    assert_eq!(hybrid.stage(), HybridTransportStage::BluetoothConnecting);
    assert_eq!(
        hybrid.poll_event(),
        Some(TransportEvent::HybridBluetoothConnecting)
    );
    hybrid.on_tunnel_established();
    assert_eq!(
        hybrid.poll_event(),
        Some(TransportEvent::HybridAwaitingPhoneConfirmation)
    );
    let resp = build_synthetic_assertion_response(
        &params,
        Base64UrlBytes::new(b"hybrid-cred".to_vec()),
        None,
    );
    hybrid.on_tunnel_response(resp.clone());
    assert_eq!(hybrid.poll_event(), Some(TransportEvent::Completed(resp)));
    hybrid.cancel();
    assert_eq!(hybrid.stage(), HybridTransportStage::Cancelled);

    // HKDF-SHA256 derivation determinism & domain separation
    let s1 = QrSecret::from_bytes([0x11; 16]);
    let s2 = QrSecret::from_bytes([0x22; 16]);
    let k1a = CableDerivedKeys::derive_from_qr_secret(&s1).unwrap();
    let k1b = CableDerivedKeys::derive_from_qr_secret(&s1).unwrap();
    let k2 = CableDerivedKeys::derive_from_qr_secret(&s2).unwrap();
    assert_eq!(k1a.eid_key(), k1b.eid_key());
    assert_eq!(k1a.tunnel_id(), k1b.tunnel_id());
    assert_eq!(k1a.psk(), k1b.psk());
    assert_ne!(k1a.eid_key(), k2.eid_key());
    assert_ne!(k1a.psk(), k2.psk());

    // Live host read-only probe never panics
    let _host_env = check_linux_passkey_environment();
}
