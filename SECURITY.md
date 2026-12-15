# Security policy

## Reporting a vulnerability

Please **do not** open a public issue for security vulnerabilities, exploit
details, leaked credentials, or private user data.

Use GitHub's private vulnerability reporting for this repository
(**Security → Report a vulnerability**) if it is enabled. If private
reporting is unavailable, open a minimal public issue that only says a
security report is available and omit technical details until a private
channel is established.

## Supported versions

Only the latest tagged release / `main` branch receives fixes. Older
snapshots, forks, and locally modified builds are unsupported.

## Scope notes

- Never commit `.env`, keystores, tokens, session files, or signing
 material. Use `.env.example` placeholders only.
- `EXPO_PUBLIC_*` values are embedded in mobile/web bundles and must
 never contain real server secrets.
- Reports are handled on a best-effort basis by the maintainer.
