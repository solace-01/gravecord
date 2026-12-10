# Personal Gravecord Fork Guide

This guide explains what `gravecord` already does to keep your account safe, what extra protections this fork adds, and how to update and build new versions on GitHub without touching code.

---

## 1. Security Audit: What `gravecord` Already Did Well vs. What We Added

### TLS & HTTP/2 Fingerprint Audit — Verdict: **LOW Risk (Already Solid)**
- **What `gravecord` already uses:** All connections to Discord (`discord.com`, `discordapp.com`, `discordapp.net`, `discord.gg`, `discord.media`) go through `wreq` (`0.16.1`) + `wreq-util` (`Chrome152` on Windows), which uses BoringSSL to match Chrome 152's TLS handshake, ALPN, HTTP/2 settings, pseudo-header order, and exact `fetch()` header order (`crates/dc-http/src/chromium.rs`).
- **Cookie & header isolation:** Long-lived Discord cookies (`__dcfduid`, `__sdcfduid`) are saved to `cookies.json` and sent **only** to Discord hosts (`discord.com` / `discordapp.com`), while Cloudflare cookies (`__cfruid`, `_cfuvid`) stay in memory for the session. Non-Discord hosts use a separate plain `reqwest` (`rustls`) client (`crates/dc-http/src/plain.rs`) with no Discord token, headers, or cookies, and redirects away from Discord are blocked (`may_follow`).
- **No TLS rewrite needed:** Because `gravecord` already uses Chrome 152 BoringSSL impersonation and strict domain isolation, the TLS/HTTP2 stack was left untouched.

### Other Layers `gravecord` Already Handled Well
- **Consistent client identity:** `User-Agent`, `X-Super-Properties`, `X-Installation-ID`, `X-Discord-Locale`, `X-Discord-Timezone`, `launch_signature`, and Gateway `IDENTIFY` properties all stay aligned for the whole session without randomizing stable identifiers (`crates/dc-proto/src/identity.rs`).
- **Browser fetch headers:** `Sec-Fetch-Site`, `Sec-Fetch-Mode`, `Sec-Fetch-Dest`, `Origin`, `Referer`, `Sec-CH-UA*`, `Accept-Language`, and `Priority` are already sent in Chromium's order.
- **Gateway `RESUME` & backoff:** `crates/dc-gateway/src/lib.rs` attempts `OP_RESUME` before falling back to a fresh `IDENTIFY`, uses jittered exponential backoff (`1s` to `60s`), and stops cleanly on `4004` authentication failures.
- **Privacy & plugins:** No telemetry (`/api/science`) or crash reporting exists. Only one plugin (`MessageClickActions`, a purely local UI plugin) is enabled by default (`app/src/plugins/registry.rs`); all network-active plugins (`Questify`, `Husk`, `RepeatMessages`, `FastDeleteChannels`, `WhoReacted`, `PauseInvitesForever`, `VoiceChatUtilities`, `FakeNitro`) are off by default, and `Questify` auto-complete requires an extra unlock.

### What This Fork Added (Isolated Hardening)
All new logic lives in `crates/dc-http/src/fork_hardening.rs` with tiny 1–5 line hook points so future upstream updates merge cleanly:
1. **Non-blocking `client_build_number` refresher:** On startup, a background task checks `discord.com/app` (once every 24 hours, cached in `build_number.json`) with a short timeout and no Discord token, updating the runtime `client_build_number` if a newer build is found and falling back safely to the built-in value offline.
2. **Default `X-Context-Properties` fallback:** Supplies standard desktop `X-Context-Properties` (`Accept Invite Page`, `Add Friend`, `Friends`) on social/write requests if a caller didn't pass one.
3. **Proactive REST rate-limit pacer & burst circuit-breaker:** Tracks `X-RateLimit-Bucket`, `X-RateLimit-Remaining`, `X-RateLimit-Reset-After`, and `X-RateLimit-Global` headers to pause before hitting `429`, and applies a cooldown if 4+ `429` responses happen within 30 seconds.
4. **Safe Mode (`GRAVECORD_SAFE_MODE`):** Blocks the highest-risk social and account-security mutations on third-party clients and shows a clear in-app toast instead.

### Hook Locations (For Future AI Sessions)
- `crates/dc-http/src/fork_hardening.rs` — All hardening logic (build refresher, context fallback, Safe Mode, rate-limit pacer/circuit-breaker).
- `crates/dc-proto/src/pin.rs` & `crates/dc-proto/src/identity.rs` — `client_build_number()` atomic runtime override.
- `crates/dc-http/src/lib.rs` — Hooks in `send_on_origin` and `request_with_client`.
- `app/src/main.rs` — Startup cache load (`load_cached_build_number`) and background refresh (`refresh_build_number`).
- `app/src/net.rs` & `app/src/ui.rs` — Surfaces Safe Mode block messages as a non-crashing UI toast.

---

## 2. How Safe Mode Works

Safe Mode is **enabled by default** (`GRAVECORD_SAFE_MODE`).

### Blocked in Safe Mode (Do These in Official Discord Web/Mobile Instead)
- **Joining servers via invite** (`POST /invites/{code}`, `PUT /guilds/{id}/members/@me`)
- **Sending or accepting friend requests** (`POST /users/@me/relationships`, `PUT /users/@me/relationships/{id}`)
- **Account security changes** (MFA/2FA setup or changes, phone number changes, account deletion/disable, or changing email/password/phone via `PATCH /users/@me`)

### 100% Unaffected Everyday Actions
- Reading and sending messages, editing/deleting your messages, replying, and adding reactions
- Opening DMs, chatting in servers, and voice/video calls
- Changing normal profile/client settings, themes, and local UI plugins

### How to Temporarily Disable Safe Mode
If you ever want to turn Safe Mode off for a single launch, start `gravecord.exe` with the environment variable `GRAVECORD_SAFE_MODE=0` (or `false` / `off`):
- In PowerShell: `$env:GRAVECORD_SAFE_MODE="0"; .\gravecord.exe`
- Close and reopen normally without the variable to turn Safe Mode right back on.

---

## 3. Safe Everyday Habits

- **Keep a consistent home IP:** Avoid hopping between VPN countries while logged into Discord.
- **Avoid frequent re-logins:** Stay signed in rather than logging out and back in repeatedly.
- **Test new builds on an alt account first:** After building an updated `gravecord.exe`, try it briefly on a secondary account before using your main account.
- **Keep network-heavy plugins off:** Leave automated or bulk-fetching plugins off unless you specifically need them.

---

## 4. One-Time GitHub Setting (Required for Upstream Sync)

Before running the **Sync Upstream** workflow for the first time, enable PR creation in your GitHub repository:
1. Open your fork on GitHub -> **Settings** -> **Actions** -> **General**.
2. Scroll to **Workflow permissions** and select **Read and write permissions**.
3. Check **Allow GitHub Actions to create and approve pull requests**.
4. Click **Save**.

---

## 5. 3-Step Future Update Guide

Whenever you want to pull updates from `LoreanXavier/gravecord`:
1. **Run "Sync Upstream":** On GitHub, go to **Actions** -> **Sync Upstream** -> **Run workflow**.
   - If you are already up to date, it exits cleanly.
   - If there is a merge conflict or an upstream `.github/workflows/` change, it aborts safely without pushing—just copy the summary/conflict list into Antigravity to resolve.
2. **Read the PR Safety Summary & Merge:** Open the new Pull Request (`Sync upstream gravecord (...)`), review the automated security & build-pin scan, and click **Merge pull request**.
3. **Run "Build Windows Portable":** Go to **Actions** -> **Build Windows Portable** -> **Run workflow** (if the PR summary noted a new `zed` commit in `README.md`, paste that new commit hash into the `zed_commit` input box), then download the portable `.zip` artifact when finished.
