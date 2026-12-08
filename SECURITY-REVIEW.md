# Wireline — security review & UI pass

**Date:** 2026-12-07
**Scope:** `server/` (axum + Postgres/Neon), `client/` (egui desktop), `server/web/index.html` (browser client), installer & dependency tree.
**Method:** manual review of auth/authz paths and SQL, browser-client sink analysis, OSV/rustsec lookups against `Cargo.lock`, local compile verification.

Verification: `cargo check --workspace` passes for `skypeline-server` and `skypeline-client` after the changes below, and the in-page web script passes `node --check`. Changes are committed on `main`.

---

## 1. Fixed in this pass

| # | Issue | Severity | Location | Change |
|---|-------|----------|----------|--------|
| 1 | **Cross-channel reaction write (IDOR).** The handler authorized the client-supplied `channel_id`, but `toggle_reaction` wrote against `message_id` without checking that the message belonged to that channel. A member of any channel could add/remove reactions on messages in private channels they cannot read. | High | `server/src/hub.rs:396`, `server/src/db.rs:778` | `toggle_reaction` now takes `channel_id`, verifies `messages.id = $1 AND channel_id = $2`, and returns `None` (dropped silently) when it does not match. |
| 2 | **Avatar enumeration.** Any logged-in user could fetch any other user's avatar by iterating numeric ids. | Medium | `server/src/avatar.rs:181` | `GET /api/avatar/{id}` now allows self, friends, or users who share a channel; otherwise `403`. UI already falls back to initials. |
| 3 | **Permissive CORS.** `CorsLayer::permissive()` allowed any origin to call the API with credentials, widening XSS/token-theft reach. | Medium | `server/src/main.rs:147` | Layer removed. The browser client is same-origin and the desktop client is not a browser, so no cross-origin access is required. |
| 4 | **No browser security headers / CSP.** The HTML was served as-is, so a future injection had no second line of defence. | Medium | `server/src/main.rs:21-45` | Added middleware setting `Content-Security-Policy`, `X-Content-Type-Options`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Permissions-Policy`, and HSTS. |
| 5 | **Vulnerable dependencies.** `jsonwebtoken 9.3.1` is affected by GHSA-h395-gr6q-cpjc / CVE-2026-25537 (type confusion in claim/key handling). `serde_json 1.0.154` is affected by RUSTSEC-2026-0649 / RUSTSEC-2026-0650 (stack-overflow DoS on deeply nested untrusted JSON). | High / Medium | `Cargo.toml`, `Cargo.lock` | `jsonwebtoken` upgraded to **12.0.0** (`rust_crypto` backend; empty HMAC keys are now rejected, which the server already enforced) and `serde_json` to **1.0.157**. |
| 6 | **Token file permissions.** `config.json` holds a 14-day bearer token; on Linux it inherited the default umask. | Medium | `client/src/config.rs:196` | File is now written and then `chmod 0600` on Unix. |
| 7 | **Icon buttons without accessible names.** Several icon-only controls relied only on `title`. | Low (a11y) | `server/web/index.html` | Added explicit `aria-label` to 9 controls; existing focus-visible styling retained. |

---

## 2. Open findings — need a product/infra decision

### 2.1 Spoofable client-IP headers — **High**
`server/src/auth.rs:79-96` trusts `cf-connecting-ip`, `x-real-ip`, and `x-forwarded-for` from *any* caller, and `server/src/auth.rs:177-189` only enforces the JWT IP binding when such a header is present.

Impact:
- Rate limiting / login throttling can be bypassed by rotating a header value.
- The IP-bound session check (`ip_fp`) can be bypassed by omitting the header entirely, because `verify_ip_binding` returns `Ok(())` when no forwarded IP is found.
- Any log/audit field derived from the IP is attacker-controlled.

Recommended fix:
1. Configure a trusted-proxy CIDR list (Cloudflare ranges, or the Render/Nginx egress range) and only read forwarding headers when the TCP peer is in it; otherwise use the peer address.
2. If no trusted proxy is configured, ignore forwarded headers completely.
3. Fail closed: if `claims.ip_fp` is set and no trustworthy IP can be derived, reject the request.

This was left unchanged because the correct policy depends on how Wireline terminates TLS in production. Tell me the proxy setup and I will implement it.

### 2.2 JWT in the WebSocket query string — **Medium**
`server/src/hub.rs:218-229`, `server/web/index.html:990` (`/ws?token=...`).

URLs leak into proxy logs, browser history, and `Referer` on any navigation. TLS mitigates transit exposure but not logging. Recommended: pass the token in `Sec-WebSocket-Protocol` (browser-compatible) or a one-time ticket issued by `POST /api/ws-ticket`.

### 2.3 Unsigned auto-update — **High**
`client/src/updater.rs:165-176` downloads `Wireline-Setup.exe` from GitHub Releases, checks only the `MZ` magic bytes, writes it to a predictable `%TEMP%\Wireline-AutoUpdate.exe`, then executes it silently with `/S` (`updater.rs:190-206`). Auto-update defaults to on (`client/src/config.rs:42`, `84-86`).

Impact: a compromised release, GitHub account, or DNS/TLS path yields remote code execution on every client. The fixed temp filename also allows local pre-creation/symlink-style hijack and a race between write and execute.

Recommended:
- Sign releases and verify the Authenticode signature (or a detached signature / pinned SHA-256) before execution.
- Download to a fresh random temp directory, not a fixed path.
- Default `auto_update` to **false** until verification exists; keep the manual "check for updates" flow.

### 2.4 `curl | bash` Linux installer — **High**
`linux/install.sh:6`, `49`: the documented install path is `curl -fsSL .../install.sh | bash`, which then downloads a tarball as root with no checksum or signature check.

Recommended: publish and verify a SHA-256 (or minisign signature) of the tarball, and make the documented flow download-then-inspect rather than pipe-to-shell.

### 2.5 User enumeration — **Low**
`server/src/friends.rs:44` returns `"user not found"` versus success, and registration (`server/src/auth.rs:347`) returns `"an account with this email already exists"`. This lets an attacker confirm whether an email/username is registered.

Recommended (if you want to close it): always return the same "request sent" response for friend lookup, and use a neutral registration response with email verification. This is a UX trade-off, so it is left as a decision.

### 2.6 Session token in `localStorage` — **Medium (defence in depth)**
`server/web/index.html:843`, `1429`, `1542` store the session in `wl_session`. With the new CSP and the escaped rendering this is not directly exploitable today, but any future XSS becomes full account takeover and the token is readable by any script on the origin.

Recommended: move the web session to an `HttpOnly; Secure; SameSite=Lax` cookie with a CSRF token, or at minimum shorten the 14-day lifetime for browser sessions.

### 2.7 CSP still needs `'unsafe-inline'` — **Medium follow-up**
The CSP added in `main.rs:35` allows inline scripts because the client is a single document with inline handlers. Moving the script into an external file and replacing inline `onclick` attributes with listeners would let you drop `'unsafe-inline'` for `script-src`, which is the main remaining XSS hardening step.

### 2.8 Desktop token at rest — **Low/Medium**
`config.json` is now `0600`, but the JWT is still plaintext. Consider the OS credential store (Windows Credential Manager / Secret Service / Keychain) if the threat model includes other local users or backup capture.

---

## 3. Dependency status

| Crate | Was | Now | Advisory |
|-------|-----|-----|----------|
| `jsonwebtoken` | 9.3.1 | 12.0.0 | GHSA-h395-gr6q-cpjc / CVE-2026-25537 — fixed in 10.3.0, further hardening in 12.0.0 |
| `serde_json` | 1.0.154 | 1.0.157 | RUSTSEC-2026-0649, RUSTSEC-2026-0650 — stack-overflow DoS on untrusted input |

No other advisories were returned for the locked versions. Recommend adding `cargo-audit`/`cargo-deny` to CI so this does not regress.

---

## 4. UI/UX pass — "Signal Copper"

Both installed skills were applied (`frontend-design`: a direction grounded in the product, not generic defaults; `ui-ux-pro-max`: contrast, spacing, empty/error states, accessible names).

The old theme was a Discord/Linear-adjacent dark blue-grey with an emerald accent — pleasant but indistinguishable from dozens of chat apps, and the desktop and web clients had drifted from each other.

**Direction:** a private line is a physical, trustworthy thing — a copper conductor on a warm porcelain surface. The interface now uses **warm graphite + signal copper** in dark mode and **porcelain + copper** in light mode. Semantic green/red are reserved for presence and danger only.

### Token set (web `:root` / `[data-theme="light"]`, desktop `client/src/theme.rs`)

| Role | Dark | Light |
|------|------|-------|
| canvas | `#14181c` | `#fbf8f2` |
| sidebar | `#0f1317` | `#f2ede3` |
| surface | `#1a2026` | `#ece5d8` |
| border | `rgba(243,239,230,.11)` | `#ddd2c0` |
| text primary | `#f3efe6` | `#1f1a14` |
| text secondary | `#c3bcae` | `#4a4238` |
| text muted | `#9a9386` | `#6d6458` |
| accent | `#e6a25e` | `#8a4b12` |
| on-accent | `#1a1208` | `#fffdf8` |
| success / danger | `#6fcf97` / `#e06c75` | `#1f7a4d` / `#b23a3a` |

Measured contrast on canvas: dark text pairs 15.6 / 9.5 / 5.9, accent 8.2; light 16.3 / 9.3 / 5.5, accent 6.4. `on-accent` on accent is 8.6 (dark) and 5.4 (light). All pass WCAG AA; most pass AAA.

### Specific changes
- **Typography:** a real type stack (`Segoe UI Variable` display/text + Cascadia Code for timestamps and code) replaces the generic system stack; display headings get tighter tracking and `text-wrap: balance`.
- **The signal-line moment:** the sign-in screen now has one product-specific element — a hairline "wire" with a copper pulse travelling along it, plus the line "A private line, and nothing in between." The card rises in on load. Everything respects `prefers-reduced-motion` (already covered by the global media query).
- **Accent discipline:** every accent background now uses `--on-accent` instead of hard-coded `#fff`; danger/success surfaces use their own on-colours. This fixed several low-contrast white-on-copper/white-on-green states in both themes.
- **Avatar palette:** the Discord-ish blue/teal/amber set was replaced with six wire/earth tones (copper, oxblood, forest, indigo, slate-teal, brass), all ≥5.9:1 with the avatar text.
- **Desktop parity:** `client/src/theme.rs` Midnight/Daylight palettes were updated to the same values, including own-bubble text on copper, so the desktop and web clients no longer diverge.
- **Accessibility:** explicit `aria-label`s on icon-only controls; focus-visible outlines remain; the in-call banner and call controls were moved off the ad-hoc green to the accent system.

### Deliberately unchanged
The call stage stays a fixed near-black video surface in both themes (correct for video legibility). Message rendering, layout metrics and all interaction flows were left intact — this was a styling/identity pass, not a restructure.

---

## 5. Suggested next steps

1. Decide the trusted-proxy policy and let me implement 2.1 (the highest remaining server risk).
2. Sign desktop releases and gate auto-update on verification (2.3); add checksums to the Linux installer (2.4).
3. Add `cargo-audit` + `cargo clippy -D warnings` to CI.
4. Optional: move the web session to an HttpOnly cookie and drop CSP `'unsafe-inline'`.
5. Smoke-test the two clients visually in both themes before release; the colour work is compile-verified only.

---

## 6. Off-database image hosting (ImgBB)

Chat images and avatars are now validated and re-encoded server-side, then uploaded to ImgBB through POST /api/images (avatars reuse the same helper). Only URLs and dimensions are written to Postgres:

- **Request path:** client -> relay (POST /api/images, bearer JWT) -> ImgBB. The IMGBB_API_KEY stays server-side; it is never sent to either client.
- **Validation:** JPEG/PNG/WebP only, animated WebP rejected, decode limits (8192 px side, 160 MB allocation, 40 MP total), re-encode strips EXIF/GPS and HTML/SVG payloads, output capped at ~6 MB and longest side 2048 px.
- **Message binding:** the endpoint returns an opaque 32-hex id. send_message references that id; the server looks it up in image_uploads (owner + unclaimed only) and attaches the stored URLs. Clients can never inject arbitrary image URLs.
- **Access:** unclaimed uploads are private to their owner. Claimed images are visible to the channels the message was sent to; GET /api/images/{id} (database fallback) re-checks channel membership.
- **Fallback:** with no IMGBB_API_KEY, chat uploads return 503 and avatars remain as small in-row JPEG blobs, so the app still runs.
- **Tradeoff (accepted):** ImgBB URLs are public-but-unguessable, and image bytes leave the relay to a third party. Anyone holding a URL can view the image. This is the price of not storing images in the 8 GB Postgres allowance; do not send sensitive images through hosted mode. Removing or rotating the key disables new uploads but does not delete already-hosted images (delete them from the ImgBB account).
