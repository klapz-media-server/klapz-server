---
paths:
  - "crates/core/src/settings.rs"
  - "crates/db/src/settings_repository.rs"
  - "crates/api/src/settings.rs"
  - "crates/api/src/library.rs"
  - "crates/api/tests/server_settings.rs"
---

# Server settings

- Every setting is declared in `settings::DEFINITIONS`: key, kind (`Choice`, bounded `Integer`,
  bounded `Decimal` without exponent or `+`, each perhaps `optional` — empty for none,
  `Boolean`, `Address`, `Languages` — codes of the `Language`s `core::translation` produces,
  each once in its list's order, `Text` on one line with a length, `Secret`), default,
  description, and `advanced` (tuning most owners never need). A test holds keys to the
  grammar and defaults to their kind.
- Key grammar: dotted lower-case words, at least two, each `[a-z][a-z0-9_]*`, ≤ 96 chars, the
  machinery first (`transcoder.h264.preset`); `general.*` is the server's as a whole
  (`general.public_url`).
- Undeclared keys are refused (`UNKNOWN_SETTING`), never stored. A stored value the setting no
  longer accepts gives way to the default.
- Owners only: `Server.settings(namespace:)` is empty for others; `updateServerSettings` is
  all-or-nothing, ≤ 100 per change.
- A setting declared `per_library` may also hold a value for one library (`library_setting`),
  which that library follows instead of the server's; a null in `updateLibrarySettings` makes it
  follow the server again. Owners only (`Library.settings`, `isInherited`, `serverValue`); a
  server-only setting is refused there (`SERVER_ONLY`).
- `analysis.*` switches and sizes the analysis' tasks (see the scan rule); `subtitles.translation.*`
  sets translation up (see the subtitles rule).
- `markers.*` switches intro and credits detection and sizes it (see the detection rule).
- `matching.concurrency` sizes the matching that follows each scan (see the scan rule).
- A `Secret` is written and never read back: `core` seals it with AES-256-GCM under the SHA-256
  of `KLAPZ_SETTINGS_KEY` (`SettingsCipher`, the key as associated data, `v1:` and base64 of
  nonce and ciphertext) before storage sees it; `ServerSetting.value` is empty for it,
  `isDefault` says whether one is set, and only the machinery opens it (`secret_of`). Without the
  key it is refused (`NO_SETTINGS_KEY`), forgetting one still works, and one that no longer
  opens reads as unset with a warning. No secret is per library.
- Read at every use, so a change applies without restart. A child process gets the engine's own
  type, never the stored text.
- A setting's server value may come from the environment: `settings::environment_variable` (key
  upper-cased, dots as `_`, no prefix; a test holds them distinct), read once at start by
  `Configured::from_environment` and laid over storage by `ConfiguredSettings` (the server's one
  `commands::settings`). Server value: env > stored > default; the stored one is left untouched.
  `readOnly` and `environmentVariable` on `ServerSetting`; `updateServerSettings` refuses it
  (`READ_ONLY`). Libraries are not concerned: a library's own value still wins and is still
  changed; one with none follows the server's, the env's. A value its setting does not take
  stops the server; a secret from it is in clear and needs no settings key.
- What is needed before the database is readable (bind address, database URL, secrets,
  directories, binaries) stays in `KLAPZ_*` environment variables (`docs/configuration.md`).
