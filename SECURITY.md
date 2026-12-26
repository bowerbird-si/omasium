# Security Policy

Omasium is a desktop web browser combining a native Rust shell with a sandboxed Chromium Embedded Framework (CEF) engine, native ad/tracker Shield, WebAuthn/Passkey stack, and local automation broker. We take security disclosures seriously.

## Reporting a Vulnerability

**Please do not report security vulnerabilities in public GitHub issues or discussions.**

Use GitHub's built-in **Private Vulnerability Reporting** to disclose issues confidentially:

- https://github.com/bowerbird-si/omasium/security/advisories/new

Include as much detail as possible:

- Affected version / git commit, architecture (`x86_64` or `aarch64` Asahi 16 KiB pages), and Wayland compositor
- Minimal reproduction steps or proof of concept
- Which trust boundary is affected (see below)

### Response Targets

- **Initial acknowledgement:** within 48 hours
- **Triage & severity assessment:** within 5 business days
- **Chromium / CEF critical security updates:** target rebuild and release within 48–72 hours of upstream `cef-rs` / CEF availability (monitored daily by `.github/workflows/cef-freshness.yml`)

## Supported Versions

During pre-1.0 development, security fixes land on `main` and the latest tagged release only.

| Version | Supported |
| --- | --- |
| Latest release (`v*`) / `main` | Yes |
| Older snapshots | No |

## Trust Boundaries in Scope

The following guarantees are hard security invariants in Omasium; any bypass is treated as a security vulnerability:

1. **Chromium Renderer Sandbox & Process Isolation:** `omasium-cef` keeps the Chromium renderer sandbox enabled (`chrome-sandbox` / user namespaces) and separates human profiles from Private sessions and external automation workers.
2. **Private Window & Tier-C Non-Persistence:** Private tabs, downloads, form inputs, and browsing history must never persist to SQLite (`omasium-store`), sync logs (`omasium-sync`), launcher indexes, or desktop recents.
3. **Human-Owner-Only Surfaces:** Owner Notes (`omasium-notes`), Password Vault integrations (`omasium-vault`), Passkey/WebAuthn prompts (`omasium-webauthn`), and Private Steps are strictly isolated from external CLI/MCP callers and web content.
4. **Local Broker Authentication (`omasium-broker`):** The local Unix domain socket enforces `0600` permissions and `SO_PEERCRED` same-UID verification; external clients receive explicitly scoped grants only.
5. **Lua 5.4 Sandboxes (`omasium-config`, `omasium-automation`):** Config and workflow VMs strip `os`, `io`, `package`, `debug`, `load`, and bytecode loading, enforce memory/instruction budgets, and restrict `require` to canonicalized config-directory files.
6. **Extension & Passkey Boundaries (`omasium-extensions`, `omasium-webauthn`):** CRX3 signatures are verified before unpacking; extensions never load in Private or external worker contexts; `rpId` and secure-context origin checks are enforced in the browser process, never trusted from renderer JS.
7. **Supply Chain & Release Artifacts:** Release archives ship with `SHA256SUMS.txt`, SPDX SBOMs, and Sigstore/SLSA build provenance attestations verifiable via:

```bash
sha256sum -c SHA256SUMS.txt
gh attestation verify omasium-*.tar.zst --repo bowerbird-si/omasium
```

## Upstream Chromium / CEF Vulnerabilities

Vulnerabilities inside Chromium itself (V8, Blink, Skia, ANGLE, Dawn) should be reported upstream via the [Chromium Vulnerability Reward Program](https://bughunters.google.com/about/rules/5745167867502592/chrome-vulnerability-reward-program-rules) as well as to us if Omasium's pinned CEF build is affected.
