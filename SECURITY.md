# Security Policy

> NOTE (updated for `v11.3.0`): Supported releases are the current minor
> and the previous minor on the install-gated lines. Prebuilt `v11.3.0` release
> assets are published for Linux x86-64, Linux arm64, macOS arm64, macOS
> x86-64, and Windows x86-64. Older minors are archival.

## Supported Versions

| Release line | Support |
| ------------ | ------- |
| Current minor (latest release) | Security and bug fixes |
| Previous minor | Security fixes |
| Older minors | Archival — no fixes |

## Reporting a Vulnerability

We take the security of WhiteMagic seriously. If you have discovered a
security vulnerability, please report it privately.

**Do NOT file a public issue.**

Instead, please report vulnerabilities by:

1. Opening a GitHub Security Advisory (preferred)
2. Emailing security@whitemagic.dev

Please include:

- Description of the vulnerability
- Steps to reproduce
- Affected versions
- Potential impact
- Suggested fix (if any)

We will acknowledge receipt within 48 hours and provide a detailed response
within 7 days.

## Security Model

WhiteMagic Gen3 (`v11.3.0`) is a trusted local single-user process. Its security model:

- **Local-first by default**: all data stays in the local LMDB store; no
  telemetry is sent anywhere by default — the only off-device paths are the
  explicit opt-ins (install funnel, product telemetry) and the optional
  read-only hosted evaluation lane.
- **Profile-gated tool surface**: `cyberbrain` is the default lean MCP profile;
  `full` exposes the extended catalog plus any feature-gated routes compiled in.
  The running binary's `tools/list` response and `wm contract --json` are the
  authoritative descriptions of exposed routes.
- **Destructive confirmation**: 12 destructive tools require an explicit
  `route=` match plus `confirm: true` and are structurally unreachable via
  natural-language routing.
- **Read-only mode**: `--readonly` refuses every tool that declares writes and
  suppresses karma, friction, and mutable-state persistence.
- **Fail-closed compartments**: unknown compartment values get no read or
  write access.
- **Privacy flags**: `is_private` memories never appear in MCP read/search/
  list/query responses; `model_exclude` memories never enter model context or
  reasoning evidence.
- **Exact transactions**: `transaction.begin/rollback` snapshot and restore
  byte-equivalent records; rollback failures stay retryable.
- **Karma chain**: SHA-256 hash chain over dispatch records, with optional
  external Merkle anchors for tamper evidence. Pre-linkage (legacy) entries
  are counted and disclosed per store by `wm doctor` as `N legacy
  (linkage-only)` — they sit outside deep verification and must not be read
  as chain-verified.
- **Input validation**: request budgets, rate limiting, parameter caps,
  injection filtering, SSRF protection, and path-traversal protection at the
  MCP boundary.

Important: `_meta.user_id` from an MCP client is not an authenticated
identity. Do not deploy the MCP server as a multi-tenant authorization
boundary.

## Host Identity and Delegation Stance (2026-09-10)

Context: Glama MCP-security series (MCP Dev Summit Mumbai 2026) —
host-as-identity-blind-spot (2026-07-25), confused-deputy HR demo
(2026-07-02), execution sandboxing (2026-06-30). Tracked as
`rsi:proposal:active` P-OBO-1 / P-DEPUTY-2.

- **Single-user local process.** WhiteMagic has no OAuth / OBO token
  issuance or validation, no SPIFFE workload identity, and no per-user
  scoping. The mesh node key (`WM_MESH_KEY` Ed25519, signed heartbeats)
  names a *device/node*, never a user. Mesh-identity scoping and key
  separation remain single-user local node boundaries.
- **Server enforces, callers assert.** Human approval (`confirm: true`)
  is not authorization: every destructive dispatch is re-checked
  server-side (Dharma/Yama gates, firebreak veto + bulk-scope law,
  compartment checks). Routing scope (gateway top-level `scope=`) and
  tool-payload scope (inner `args.scope`, e.g. `code.claim` lease scope)
  are separate namespaces — inner scope never re-routes (Q03 regression
  `pinned_proxy_preserves_inner_args_scope`).
- **Audit carries both ends where known.** Write-audit journal entries
  record the dispatch actor from server-side context plus optional
  OBO-shaped delegation fields (`actor_act`, `actor_on_behalf_of`,
  `delegation_chain` — opaque, server-asserted, absent by default).
  Client-supplied identity claims are never trusted for authorization.
- **Four-A's self-check** (per deployment, answer honestly):
  Administer — can you name/suspend/deprovision every node holding
  credentials? Authenticate — short-lived node keys with rotation, or
  standing keys? Authorize — least-privilege profiles per store,
  destructive surface enumerated? Audit — can you replay who did what,
  through which agent, last Tuesday, from the karma chain + journal
  alone? Any "not really" is a known gap, not a silent assumption.

## Hosted Surface (`mcp.whitemagic.dev` & `api.whitemagic.dev`)

The local `whitemagic` binary described above is a single-user local process.
Separately, the project operates an optional hosted evaluation and API lane
for remote MCP clients and pay-per-call x402 callers:

- **Endpoints**: `https://mcp.whitemagic.dev` (read-only public corpus MCP
  lane and OAuth 2.1 authorization server) and `https://api.whitemagic.dev`
  (public API gateway). Both serve RFC 9116 disclosure metadata at
  `/.well-known/security.txt`.
- **OAuth 2.1 hardening**: Authorization Code + PKCE (`S256` only), RFC 8414
  and RFC 9728 metadata, RFC 8707 `resource` indicator validation on
  `/authorize` and `/token` (`invalid_target` on mismatch), and RFC 9207 `iss`
  authorization-response parameters
  (`authorization_response_iss_parameter_supported: true`).
- **Fail-closed monetization**: Paid x402 routes reject unauthenticated or
  unpaid requests with HTTP `402` before executing billable operations; the
  hosted lane holds no user private stores or local LMDB data.
- **Boundary**: Do not send private local memories, secrets, or personal data
  to the hosted evaluation lane. Report hosted-lane vulnerabilities privately
  via GitHub Security Advisory or `security@whitemagic.dev`.
