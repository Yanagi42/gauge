# Security Policy

## Trust Boundary & Privacy Guarantees

Gauge is designed as a **strictly offline, read-only local telemetry viewer** for AI coding agent logs:

- **Zero network activity**: Gauge makes zero outbound or inbound network connections. Release CI verifies that `gauge.exe`, `gauge-cli.exe`, and `agy-statusline.exe` have zero static PE imports of Windows networking DLLs (`winhttp.dll`, `wininet.dll`, `ws2_32.dll`, `dnsapi.dll`, `urlmon.dll`).
- **Strictly read-only log scanning**: Routine scanning opens only whitelisted plain-text log files under each agent's directory and verifies canonical handle containment (`GetFinalPathNameByHandleW` on Windows) to reject symlink / junction escapes.
- **Zero credential or database access**: Gauge never opens SQLite databases (`*.db`, `*.sqlite*`), OAuth tokens, `.credentials.json`, `auth.json`, or shell history files.
- **App-local companion state only**: All Gauge state (`archive/YYYY-MM.json`, `pricing.json`, `budget.json`, `session_meta.json`, `statusline_state.json`, `claude_statusline_state.json`, `statusline_metrics_cache.json`, `statusline_config.json`, `terminal.json`) stays in Gauge's own directory. Statusline snapshots strip PII (`email`, `cwd`, `workspace`, `session_id`, conversation text) before atomic write, and `statusline_metrics_cache.json` stores only PII-free hashed-key aggregates for settled transcripts.
- **Explicit opt-in for `/statusline` edits**: Gauge never modifies `~/.gemini/antigravity-cli/settings.json` or `~/.claude/settings.json` silently. Only explicit user-confirmed actions create a backup (`settings.json.gauge.bak`) and update the `statusLine` key while protecting third-party configurations.

## Supported Versions

Only the latest release on the `main` branch receives security fixes.

## Reporting a Vulnerability

Please report security issues privately via **GitHub Security Advisories** (`https://github.com/Yanagi42/gauge/security/advisories/new`) rather than opening a public issue. Include reproduction steps, affected version, and whether the issue involves path traversal, unexpected file writes, or privacy leakage under `--redact` / redaction mode.
