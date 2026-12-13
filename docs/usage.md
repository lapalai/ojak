# Ojak user guide

[Back to README](../README.md) · **English** · [한국어](usage.ko.md) · [Bahasa Indonesia](usage.id.md)

Start with the [download and setup steps](../README.md#download). This guide covers account selection, optional integrations, updates, and troubleshooting. Ojak is an early preview; use only your own accounts and review the [disclaimer](../README.md#disclaimer).

## Account selection

Ojak selects an account for a new managed CLI session, not for every message. A running conversation stays with that account. Available quota is not the only condition: login status, fresh usage data, concurrency slots, and your allocation settings also matter. This is not a reservation of quota with the provider.

For a verified Claude account, `maxConcurrency: 0` means **no managed-conversation count limit**; values 1–32 apply a finite limit. Starting with 0.22.5, newly connected Claude accounts start at 0 (no limit) and Codex accounts at 1; Codex stays at 1 because concurrent sessions on one Codex login are not verified. Choose **Parallel sessions per account** in the allocation settings, or use the `account.update` RPC. Values on already connected accounts are not changed automatically. Removing the count limit does not remove shared quota, authentication checks, or protection against resuming the same conversation concurrently.

If the terminal reports `NO_ELIGIBLE_ACCOUNT` and says it is running the original CLI, that launch is **not managed by Ojak** and will not appear as a managed session. This fallback applies to the connected `claude`/`codex` commands; `aam run` does not fall back to an unmanaged launch. Authentication overrides and unsupported options are not silently bypassed.

To continue a conversation started through the original Claude CLI, run `claude -c` or `claude --continue` in the same directory. If there is no managed history and the default route applies, the original CLI selects the conversation in its default profile (`CONTINUE_UNMANAGED`). This exception does not apply to project routes, explicit accounts, or parent managed contexts. Known managed conversations keep their original account; active or unverified conversations are not bypassed.

Inspect the reasons without reserving an account:

```sh
aam explain --tool claude
# For Codex:
aam explain --tool codex
```

| Code | What it means |
|---|---|
| `QUOTA_EXHAUSTED` | An applicable usage limit has been reached. |
| `QUOTA_STALE` / `QUOTA_UNKNOWN` | Usage data is too old or unavailable for automatic selection. Refresh usage and check the account's login. |
| `CAPACITY_RESERVED` | Another session holds a slot, or Ojak has not confirmed that it ended. |
| `MODEL_LIMIT_GUARD` | A model-specific limit is exhausted. This is a warning when the CLI chooses the model; explicitly requesting that model can exclude the account. |
| `RESERVE_DEPRIORITIZED` / `RESERVE_FALLBACK` | The account is within the safety reserve. Ojak prefers other eligible accounts with more quota, but can use the remaining quota if none are available. These are priority explanations, not a hard ban. |
| `USE_BEFORE_RESET` | Only in the "Use before it expires" mode. The account is within the safety reserve, but its weekly-style limit resets within the "Resetting soon" window (48 hours by default), so the reserve would be lost at the reset anyway. New sessions take this account first, soonest reset first. Running sessions never move, so Ojak cannot guarantee the last percent is used if no new work starts before the reset. Used-up, blocked, signed-out accounts and accounts over 85% of their 5-hour limit are never chosen this way. The 5-hour rule applies only where a 5-hour limit exists; some plans (verified Claude Ultra, ChatGPT Pro) have none and are judged by their weekly limit alone. |

### Continue after a limit is reached

For interactive Claude Code and Codex terminals launched through Ojak, an explicit usage-exhaustion record triggers automatic continuation on another eligible account. Ojak first confirms that the old process and its descendants have stopped and the service has released the lease, then reopens the same conversation. There is no `[Y/n]` prompt. It never revisits an account in the same chain and allows at most eight switches per invocation. If no eligible account remains, or termination or conversation identity cannot be confirmed, it stops with an explanation.

Noninteractive commands (`claude -p`, `codex exec`, etc.), pipes, nested sessions, ephemeral sessions, `--worktree`, and options that cannot safely be carried over do not switch automatically. Ordinary rate-limit errors, network failures, and user cancellation do not trigger a switch. Detection also depends on the native CLI writing a supported structured exhaustion record. When it cannot detect one, exit the CLI and continue manually from the same project folder:

```sh
aam continue
```

Ojak copies the conversation history, not the login credentials. The conversation reopens in a new process; it is not an uninterrupted switch inside the running CLI. The first request may consume more tokens because the prompt cache is rebuilt. Claude Code may also show its first-run screens for a profile that has not been used interactively before.

### Shared settings

Account credentials are not shared. On macOS, Ojak links supported extension folders from `~/.claude` and `~/.codex` into managed profiles and copies selected settings. On Windows, it copies selected settings but does not link those folders. Do not assume every skill or plugin folder is shared on Windows. The exact allowlists are in the [launcher documentation](domains/launcher.md).

### Authentication conflicts

`AUTH_OVERRIDE_CONFLICT` means an API key, custom base URL, auth helper, or other conflicting option would change how the account authenticates. Ojak stops rather than silently rewriting your configuration. Review the named setting; never paste its secret value into an issue. Manage account logins through Ojak's account controls rather than auth-changing commands through the managed shim.

## omp integration

**Optional, off by default.** The usage view and managed Claude Code/Codex launches do not require the bridge. Enabling it passes subscription credentials through a local proxy and may conflict with provider terms. Read the [disclaimer](../README.md#disclaimer) first.

```sh
aam omp-broker connect && aam omp-bridge connect
```

Ojak registers providers named `ojak-*` for the available logins. Open a **new omp session** and select an `ojak-*` model with `/model`. Requests using the original providers do not go through Ojak's account assignment.

- **Claude / Codex:** use either an official CLI account registered in Ojak or the original provider login in omp. You do not need to sign in twice.
- **Gemini (Antigravity), Grok, Z.AI:** use the original provider login in omp.
- Accounts added later are normally picked up within about a minute.
- Claude uses its original keychain or credential file; Codex uses file-backed auth profiles. Official CLIs handle renewal. Ojak does not automatically change a different Codex credential store to file storage.

See the [bridge documentation](domains/omp-bridge.md) for implementation details.

## Token estimates and provider charges

The token-and-cost view reads local omp, Claude Code, and Codex records for today, this month, and all time. API-price estimates are **not your subscription bill, a credit balance, or a spending cap**. Unknown model prices are shown separately. The first scan can continue in the background after the window closes; the characters shown during scanning are not a usage chart.

Two optional settings let Ojak assign new work to **Codex credits** or **Claude extra usage** after subscription quota is exhausted. Both are off by default. When enabled, eligible accounts with subscription quota still take priority; after a reset, new assignments can use subscription quota again.

The provider may charge you. Ojak cannot see the amount charged or stop an already-running official CLI from switching to a paid usage path. A confirmation before an unmanaged launch is not a guarantee against all provider charges. Credit-balance support depends on what Codex reports, and the credit/extra-usage path has not yet been confirmed with a real paid account.

### Credit amount and dates for each API key

Go to **Connections → API keys → Anthropic → Amount & period** on the key you want to manage. The key list shows each saved expiry and estimated remaining credit. New entries apply only to the selected key; editing an existing entry preserves its recorded spending. Keys already sharing one credit balance are marked as shared, and editing them requires reviewing which keys are affected.

Dates use the device time zone shown on screen. Enter an exact expiry or optionally save a subscription billing date to estimate it. OpenAI keys do not have this credit-period setting. **Usage → Assignment settings** retains only usage rules such as using API credit before expiry. Amounts and dates are manually confirmed inputs, not a Console balance fetched by Ojak.

## Updates

Use the update check in **Settings → About**. Builds configured with the updater public key also check at startup and every 24 hours, and show an update badge in the menu bar/tray popover. Builds without a configured key do not show the updater UI. Updater signatures are separate from Apple notarization and Windows code signing.

**Finish your work before updating.** Installing an update restarts the Ojak service and can briefly interrupt omp bridge sessions. If there are managed sessions or recent bridge requests, the app offers an update/later choice. The Windows installer stops if it finds active or uncertain managed sessions.

If in-app updating is unavailable, download the new DMG or setup.exe from [Releases](https://github.com/lapalai/ojak/releases/latest). A signing-key change can require manual installation; the 0.1.0 → 0.1.1 transition was one such case.

### After a manual reinstall

- **Mac:** replacing `Ojak.app` does not necessarily replace the running service. Open the app and use **Restart service** if a version-mismatch notice appears. Before restarting it lists what would be interrupted (omp responses in progress, Claude/Codex terminal conversations) and asks first; with nothing running it restarts directly. Restarting cuts omp responses in progress, while terminal conversations keep running. The CLI equivalent is `aam service restart` (it refuses with the same list; add `--force` to go ahead); check the result with `aam service status` or `aam setup --check` (`serviceVersionMismatch`).
- **Windows:** run setup.exe as the same normal user. It checks sessions, stops the app-owned service, replaces and verifies the files, and restarts the service if it was registered to start at sign-in. Quit Orca and omp first.

For maintainers only, a direct macOS restart is `launchctl kickstart -k gui/$(id -u)/ai.aam.service`, followed by `aam integration install`. Unlike the safe restart action, this does **not** check managed sessions first.

## Windows installation

Do not install or run the installer as administrator. Verify that the installer came from [this repository's releases](https://github.com/lapalai/ojak/releases/latest). If antivirus quarantines `aam.exe` or `aam-service.exe`, review the detection and source before considering a file-specific exception; do not turn off protection globally. If unsure, report the detection without credentials or personal data.

Starting with 0.7.0, if a program is still using Ojak's executable (`INSTALLER_FILES_BUSY`), a non-silent installer shows the affected `aam.exe` processes and their launching apps (names and process IDs only). It asks for permission before closing anything. Only `aam.exe` from that installation, running as the same user in the same login session, can be closed. Launching apps such as Orca/omp are shown for context and are not closed.

1. **Close normally.** After you agree, the installer asks those programs to close and then continues the update. Every job those programs are running may stop, and closed programs are not reopened automatically. Conversations are not restored automatically.
2. **Force close is a separate choice.** Only if a program does not close normally, the installer shows a second warning that unsaved data or running work may be lost. Nothing is force-closed unless you agree to that second prompt.
3. **New processes need new consent.** If a new process starts using the executable, the installer asks again; earlier consent does not carry over. If processes keep restarting, it stops safely after at most three rounds.
4. **Cancel stops everything.** Canceling (`INSTALLER_CLOSE_CANCELLED`) closes nothing further and replaces no files. Programs you already allowed to close stay closed.
5. **Silent installs (`/S`) never close programs.** They fail with `INSTALLER_FILES_BUSY` instead.

If a program the installer cannot close is still holding the file, or the installer stops for another reason:

1. Finish running Claude Code/Codex tasks, then normally quit the launching app that keeps starting the worker (such as Orca/omp). Closing only its window may leave the observer running and lock `aam.exe`.
2. Retry setup. When it stops at this safety check, it has not replaced the application files.
3. If the installer details mention `installer recover`, an earlier install may have been interrupted. With Orca/omp closed, [report the issue](https://github.com/lapalai/ojak/issues) rather than editing the database or forcing file replacement.

Inspect the installer's details and `%TEMP%\Ojak-installer.log`. Starting with 0.6.3, failures record the stage (`stage`), helper exit result (`exit`), and actual error code (`code`). Older generic messages do not establish that running work caused the failure. Review and redact any log before sharing it.

- `SESSION_BUSY` / `INSTALLER_FILES_BUSY`: finish running work, close the program that is using Ojak (often Orca/omp) normally, then retry. Silent installs never close programs.
- `INSTALLER_CLOSE_CANCELLED`: you canceled the close prompt. No further programs were closed and no files were replaced.
- `OMP_CONFIG_FAILED`: previous omp connection settings could not be restored. Check the omp installation and executable. An installation never connected to omp can be removed without omp.
- `LEASE_STATE_UNKNOWN`: the service is stopped and saved session safety cannot be established. Restart the Ojak service and check running work; do not delete the database or leases manually.
- `HELPER_RESULT_UNAVAILABLE`: the helper did not leave an error-code file. `exit=error` means launch failed; `exit=timeout` means nsExec timed out. Check installer details and antivirus quarantine history.

## A session's slot stays reserved

Ojak does not release a slot merely because time has passed. Check the session state:

- **`SUSPECT`:** the launch result or process liveness is not confirmed. This often resolves while the launcher is still alive.
- **`ORPHANED`:** supervision was lost before the launcher could report completion. Descendant processes may still exist.

A suspended `claude -p` process or a launcher terminated with `kill -9` can cause this. Finish the specific task normally first. On **macOS**, you can inspect suspended processes; `T` in `STAT` means suspended:

```sh
ps -o pid,ppid,stat,command -ax | grep '[c]laude -p'
```

Only after identifying your own stopped process and deciding to end it, use `kill -TERM <pid> && kill -CONT <pid>`. Do not paste a PID from someone else's example or terminate unrelated tasks. `CONT` lets the stopped process handle the termination signal. If the launcher also dies, its completion report may still be lost.

An orphaned slot with recorded descendants can be released once those descendants and the original process group are confirmed gone. Without descendant records, Ojak may need a reboot to establish that nothing remains. After a reboot, the service can release it. **Do not edit the service database to free a slot.** Other eligible accounts can still receive work.

## Advanced macOS installation

Read [install.sh](../install.sh), then save a copy in a new working directory and review it before running:

```sh
curl -fsSL https://raw.githubusercontent.com/lapalai/ojak/main/install.sh -o install.sh
```

```sh
sh install.sh --dry-run
sh install.sh
```

The script resolves a public release, checks the arm64 DMG against `SHA256SUMS`, and installs to `~/Applications/Ojak.app`. Existing installations must pass the safe service-stop check before replacement; active or uncertain managed sessions block the update. Setup is verified with `aam setup --check`, not `--status`. A checksum is not Apple notarization. An installed app with incomplete setup is reported separately from a ready installation.

| Option | Effect |
|---|---|
| `--version 0.5.8` | Select that public release instead of the latest release. |
| `--dry-run` | Show the plan without installing or changing settings. |
| `--with-omp` | Also connect an existing omp installation; explicit opt-in, subject to the [integration risks](#omp-integration). |
| `--system` | Install in `/Applications`; only this installation mode uses sudo. |
| `--skip-service` | Skip service setup for a new or same-version install. Replacing an existing app requires a guarded stop, so this option cannot be used for replacement. |
| `--skip-integration` | Skip `aam integration install`. |
| `--skip-shell` | Skip `aam shell install`. |
| `--clear-quarantine` | Explicitly remove the copied app's quarantine attribute. Off by default; not notarization. Prefer the normal macOS approval flow. |

To set up the service and terminal integration without the desktop setup flow, use `aam setup`. Automatic shell PATH setup is for zsh; follow the setup diagnostics for other shells.

## Linux (headless server)

Linux support (0.38.0) is for servers: the `aam` CLI, `aam-service`, the `claude`/`codex` shims and the omp bridge. There is **no desktop app** and Ojak does not store API keys on Linux (use the device hub's API keys). Supported: Ubuntu 22.04+ and Debian 12+, x86_64 and aarch64.

```sh
curl -fsSL https://raw.githubusercontent.com/lapalai/ojak/main/install.sh -o install.sh
sh install.sh --dry-run
sh install.sh
```

The script picks `ojak-<version>-linux-<x86_64|aarch64>.tar.gz` from the public release, checks it against `SHA256SUMS`, unpacks it to `~/.local/lib/ojak/<version>/`, links `~/.local/bin/aam` and `aam-service`, runs `aam setup`, and registers the `systemd --user` unit `aam-service.service`. No `sudo` is used. Offline: `OJAK_LOCAL_TARBALL=/path/ojak-<version>-linux-<arch>.tar.gz sh install.sh`.

- Data lives in `${XDG_DATA_HOME:-~/.local/share}/AI Account Manager`. Check the service with `aam service status` or `systemctl --user status aam-service`.
- To keep the service running after you log out, enable lingering yourself: `loginctl enable-linger $USER`. Ojak only tells you; it never changes this.
- The terminal PATH block goes into the login file bash reads (`~/.bash_profile`, `~/.bash_login` or `~/.profile`), or `~/.zshrc` for zsh. Open a new login shell to apply it.
- Join the device hub with `aam hub join` (invite string) or `aam hub request --url <hub>` (approval code from an already joined device).
- Remove with `sh install.sh --uninstall`; accounts, profiles and logs are kept.

## Windows terminal installation

Read [install.ps1](../install.ps1), then save it in a new working directory using ordinary-user PowerShell:

```powershell
Invoke-WebRequest -UseBasicParsing https://raw.githubusercontent.com/lapalai/ojak/main/install.ps1 -OutFile install.ps1
```

Review the downloaded script before running:

```powershell
.\install.ps1 -DryRun
.\install.ps1
```

Use `-Version 0.5.8` to choose a public release, `-WithOmp` to opt in to an existing omp integration, and `-Help` for usage. The script verifies the x64 installer checksum and invokes the normal NSIS installer with its session/file-lock safeguards. Quit Orca and omp before updating; do not let an agent terminate its own session. If local script execution is blocked, use the manual setup.exe installation rather than disabling security policy. The unsigned-installer warning still applies.

For agent-driven installation on either OS, use the [shared agent guide](install-for-agents.md). Login approval can still require your input. `aam setup --status` does not check commands and must not be polled for `ready: true`.


## Uninstall and data locations

**Mac:** run `aam deactivate` to undo the connections Ojak added. To remove the app bundle too, run `sh install.sh --uninstall` from a repository checkout or a directory containing the reviewed install script. Use `--uninstall --system` for a copy installed in `/Applications`.

**Windows:** use **Settings → Apps → Ojak → Uninstall**. Ojak restores its omp connections before stopping the service. Removal stops if managed tasks are still running; finish them or restart the PC and try again. `aam deactivate` also restores the integrations without removing the app.

Accounts, profiles, and logs are retained after uninstalling:

| Platform | Ojak data directory |
|---|---|
| macOS | `~/Library/Application Support/AI Account Manager` |
| Windows | `%APPDATA%\AI Account Manager` |

This directory includes SQLite account/allocation records, `integration.json`, `ui-settings.json`, and logs. Credentials remain in the relevant official CLI credential stores or profiles; do not share profile folders. Ojak does not send usage telemetry or upload diagnostics. Provider requests and GitHub update checks still use the network. See [Security](../SECURITY.md) for credential handling and private reporting.
