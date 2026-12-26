# Tema Settings — Printers Design

## Overview

Add full printer management to `tema-settings` (under the **Hardware** sidebar section), matching GNOME Control Center's Printers panel: viewing configured CUPS printers and their ink/toner supply levels, managing active print jobs, discovering and adding local USB and network IPP/AirPrint printers, configuring per-printer default printing options, and editing printer details and drivers/PPDs.

All reads and test-page submission use a minimal, zero-dependency pure-Rust IPP/HTTP client over CUPS's local Unix socket (`/run/cups/cups.sock`). All privileged mutations and device discovery use `org.opensuse.CupsPkHelper.Mechanism` over the system D-Bus, which natively triggers Polkit authorization through `tema-shell`'s Polkit authentication sheet.

---

## Goals

- **Zero new external dependencies and zero C FFI:** Talk directly to CUPS over `/run/cups/cups.sock` using a self-contained IPP/1.1–2.0 over HTTP/1.1 Unix-socket client, and reuse `zbus` for `cups-pk-helper`.
- **Native Polkit integration:** Every privileged CUPS mutation (add, remove, set default, enable/pause, share, edit info/location/URI/options/PPD, cancel/hold/resume/restart jobs) goes through `org.opensuse.CupsPkHelper.Mechanism`, triggering `tema-shell`'s existing Polkit modal seamlessly.
- **Full GNOME Control Center feature parity:**
  - Printer list with live status, location, make/model, default indicator, and ink/toner supply bars.
  - Per-printer quick actions: Set as Default, Enable/Pause (accepting jobs / enabled), Print Test Page, Remove (inline two-step confirmation).
  - Active print jobs view with Hold/Resume, Cancel, and Restart (for `processing-stopped` jobs).
  - Add Printer flow: auto-discovery of local USB and network IPP/AirPrint/mDNS devices (`DevicesGet`), one-click IPP Everywhere (`everywhere`) setup for IPP/AirPrint printers, manual URI entry (`ipp://`, `ipps://` in M2; `socket://`, `lpd://`, and PPD override in M3).
  - Per-printer Printing Options modal: paper size (`media`), two-sided printing (`sides`), color mode (`print-color-mode`), orientation (`orientation-requested`), print quality (`print-quality`), and resolution (`printer-resolution`).
  - Per-printer Details modal: edit description/info, location, device URI, network sharing toggle (`printer-is-shared`), and searchable driver/PPD picker (`CUPS-Get-PPDs`).
- **Graceful degradation:** Clear empty/error states when `cupsd` is stopped/unavailable or when `cups-pk-helper` is not installed (with a clear hint and escape hatch to `http://localhost:631`), and zero idle overhead when `tema-shell` runs in daemon mode or when the user is not viewing the Printers page.
- **Responsive UI & clean shutdown:** Slow CUPS operations (network printer discovery, PPD listing, Polkit-gated D-Bus calls) never block the UI thread, other D-Bus hardware backends, or `tema-settings` window close.

## Non-Goals

- Running or managing `cupsd` lifecycle (no `systemd` unit start/stop from `tema-settings`).
- Renaming CUPS queue names (`PrinterRename` — users edit the human-readable Description/Info and Location instead).
- Implementing a full generic HTTP/2 or TLS client, remote CUPS server administration, or IPP-over-HTTPS to remote servers (only local `/run/cups/cups.sock` is spoken by the IPP client; CUPS itself handles outbound network printing to remote `ipp://`/`ipps://` printers).
- Custom PPD file parsing beyond what CUPS exposes through IPP attributes (`media-supported`, `sides-supported`, etc.) and `CUPS-Get-PPDs` metadata.
- CUPS printer classes management (`ClassAddPrinter` / `ClassDelete`), job sheets/banners, or per-user ACL lists (`PrinterSetUsersAllowed`/`Denied`).
- Adding printer status or quick-toggles to the `tema-shell` bar or Control Center (Printers lives exclusively in `tema-settings`).

---

## Architecture

The feature is split into three clean layers that match existing `tema-settings` hardware integrations (Wi-Fi, Bluetooth, Power, Date & Time):

```
┌─────────────────────────────────────────────────────────────────────┐
│  tema-settings UI                                                   │
│  ┌──────────────────────┐  ┌─────────────────────────────────────┐  │
│  │ Printers Page        │  │ Modals (scrollable + multi-field)   │  │
│  │ • Printer cards      │  │ • Add Printer (discovery + manual)  │  │
│  │ • Ink/toner bars     │  │ • Printing Options (IPP defaults)   │  │
│  │ • Active jobs list   │  │ • Printer Details + PPD picker      │  │
│  └──────────┬───────────┘  └──────────────────┬──────────────────┘  │
└─────────────┼─────────────────────────────────┼─────────────────────┘
              │ DbusSnapshot (read)             │ Printer commands (write)
              ▼                                 ▼
┌─────────────────────────────────────────────────────────────────────┐
│  Printers Backend (SettingsClient mode only, off main D-Bus loop)   │
│  ┌──────────────────────────────┐  ┌─────────────────────────────┐  │
│  │ Pure-Rust IPP/HTTP Client    │  │ cups-pk-helper D-Bus Proxy  │  │
│  │ over /run/cups/cups.sock     │  │ (zbus, system bus, Polkit)  │  │
│  │ • CUPS-Get-Printers          │  │ • DevicesGet (discovery)    │  │
│  │ • CUPS-Get-Default           │  │ • PrinterAdd / Delete       │  │
│  │ • Get-Printer-Attributes     │  │ • PrinterSetDefault/Enabled │  │
│  │ • Get-Jobs                   │  │ • PrinterSetAcceptJobs      │  │
│  │ • CUPS-Get-PPDs              │  │ • PrinterSetShared/Info/... │  │
│  │ • Print-Job (test page)      │  │ • PrinterAddOptionDefault   │  │
│  │                              │  │ • JobCancelPurge / Hold / … │  │
│  └──────────────┬───────────────┘  └──────────────┬──────────────┘  │
└─────────────────┼─────────────────────────────────┼─────────────────┘
                  ▼                                 ▼
          /run/cups/cups.sock         org.opensuse.CupsPkHelper.Mechanism
                (cupsd)                        (Polkit → tema-shell)
```

### Contracts between parts

1. **IPP Transport & Codec (read + test-page contract):**
   - Connects to `/run/cups/cups.sock` via `UnixStream`, frames HTTP/1.1 `POST /` (or `POST /printers/<name>` for `Print-Job` and `Get-Printer-Attributes`) with `Host: localhost`, `Connection: close`, `Content-Type: application/ipp`, and no `Expect: 100-continue`. Handles both `Content-Length` and `Transfer-Encoding: chunked` responses, and enforces bounded read/write timeouts so a stalled `cupsd` cannot hang the worker.
   - Encodes/decodes RFC 8010 binary IPP messages (version 2.0 with 1.1 compatibility, operation/status code, request ID, attribute group tags, and typed values: `integer`, `enum`, `boolean`, `keyword`, `nameWithoutLanguage`, `textWithoutLanguage`, `uri`, `charset`, `naturalLanguage`, `resolution`, `rangeOfInteger`, `no-value`/`unknown`, plus multi-valued attribute continuations).
   - Exposes 5 high-level typed operations (built on 6 IPP requests):
     - **List configured printers (`CUPS-Get-Printers` + `CUPS-Get-Default`):** queries `CUPS-Get-Printers` (`0x4002`) for queue state, state reasons, location, info, make/model, device URI, accepting-jobs flag, shared flag, and marker (ink/toner) arrays (`marker-names`, `marker-colors`, `marker-levels`, `marker-types`), combined with `CUPS-Get-Default` (`0x4001`, treating `client-error-not-found` as no default) to set each printer's `is_default` flag.
     - **Printer options (`Get-Printer-Attributes`):** fetches a single printer's supported and default options (`media-supported`/`media-default`, `sides-supported`/`sides-default`, `print-color-mode-supported`/`print-color-mode-default`, `orientation-requested-supported`/`orientation-requested-default`, `print-quality-supported`/`print-quality-default`, `printer-resolution-supported`/`printer-resolution-default`). Converts IPP `enum` (`orientation-requested`, `print-quality`) and `resolution` (`x, y, units`) values cleanly to/from canonical CUPS string forms (`"3"`..`"6"`, `"3"`..`"5"`, `"600dpi"` / `"600x300dpi"`).
     - **Active print jobs (`Get-Jobs`):** queries `which-jobs = "not-completed"` (with `my-jobs = false` so all active queue jobs are visible), extracting job ID, printer name (parsed from `job-printer-uri`, e.g. `ipp://localhost:631/printers/<name>`), title, user, state, size/pages, and creation time.
     - **Installed PPDs/drivers (`CUPS-Get-PPDs`):** lazily queried with `requested-attributes` restricted to `ppd-name`, `ppd-make-and-model`, `ppd-device-id`, and `ppd-natural-language` to keep payload size minimal.
     - **Print test page (`Print-Job`):** sets `requesting-user-name` to the current OS user (so the user owns the job and can cancel/hold it without admin Polkit). Reads `/usr/share/cups/data/testprint` and sends it with `document-format = application/vnd.cups-pdf-banner` when present; otherwise sends a tiny embedded valid single-page PDF with `document-format = application/pdf`.

2. **`cups-pk-helper` D-Bus Adapter (discovery & mutation contract):**
   - Connects lazily to `org.opensuse.CupsPkHelper.Mechanism` at `/` on the system bus (reusing `zbus`'s system `Connection`, whose `method_timeout` defaults to `None` so Polkit-gated calls do not time out while the user is typing their password or while network discovery is running).
   - Surfaces a distinct availability flag and human-readable error strings when `cups-pk-helper` is missing or when Polkit authorization is dismissed/denied, without crashing or re-prompting in a loop.
   - Wraps:
     - Discovery: `DevicesGet` (note: Polkit-gated via `auth_admin_keep`; if the user cancels auth, the Add Printer modal surfaces a non-blocking message and keeps manual URI entry usable without re-prompting).
     - Printer creation: `PrinterAdd(name, uri, ppd, info, location)` followed immediately by `PrinterSetEnabled(name, true)` and `PrinterSetAcceptJobs(name, true, "")` (since CUPS creates new queues stopped and rejecting jobs by default).
     - Printer removal & settings: `PrinterDelete`, `PrinterSetDefault`, `PrinterSetEnabled`, `PrinterSetAcceptJobs`, `PrinterSetShared`, `PrinterSetInfo`, `PrinterSetLocation`, `PrinterSetDevice`.
     - Changing PPD/driver (M3): calls `PrinterAdd(name, current_uri, new_ppd, current_info, current_location)` (since `cups-pk-helper` has no separate `PrinterSetPpd` method).
     - Default options (M3): `PrinterAddOptionDefault(name, option, values)` and `PrinterDeleteOptionDefault(name, option)` using the **base** option name (`"media"`, `"sides"`, `"print-color-mode"`, `"orientation-requested"`, `"print-quality"`, `"printer-resolution"` — `cups-pk-helper` appends `-default` itself).
     - Job controls: `JobCancelPurge(id, false)`, `JobSetHoldUntil(id, "indefinite")` (Hold), `JobSetHoldUntil(id, "no-hold")` (Resume), and `JobRestart(id)` (only invoked for `processing-stopped` jobs).

3. **State Snapshot & Command Flow (backend ↔ UI contract):**
   - Runs **only** in `SettingsClient` mode (never in `tema-shell`'s daemon runtime).
   - Publishes `PrintersState` inside the shared D-Bus snapshot (service status: `Available` / `CupsUnavailable` / `Error`, `cups_pk_helper_available`, configured printers, active jobs, discovery status + discovered devices, lazily cached PPD list stored behind `Arc<Vec<PpdEntry>>` with generation-based equality so unrelated hardware snapshots never deep-clone or deep-compare thousands of PPD entries, per-printer loaded options, and last action feedback/error), waking the UI thread via the existing wakeup pipe.
   - Executes all slow/blocking operations (IPP socket calls, `DevicesGet`, `CUPS-Get-PPDs`, and Polkit-gated `cups-pk-helper` calls) off the main D-Bus select loop on detached/cancellable worker tasks so Wi-Fi/Bluetooth/Power events are never delayed AND `DbusRuntime::drop()` never hangs `tema-settings` exit if a Polkit prompt or discovery scan is in flight.
   - Refreshes automatically when the user opens the Printers page, after any mutation succeeds, and on explicit user refresh (plus lightweight periodic refresh while active print jobs exist on the Printers page).

4. **UI & Modals (`tema-settings`):**
   - Adds **Printers** under the **Hardware** sidebar section, and updates the sidebar navigation container to scroll vertically (or compact cleanly) so all 16 navigation items remain accessible at `DEFAULT_WINDOW_HEIGHT = 640` and `MIN_WINDOW_HEIGHT = 480`.
   - Extends `SettingsModal` with **scrollable modal body/list support** and **multi-field text focus** (click-to-focus + `Tab`/`Shift+Tab` cycling), so multi-field and long-list modals work cleanly at all window heights.
   - Main Printers page displays:
     - Header with Refresh and **Add Printer** buttons, plus inline status/error banner when relevant.
     - Configured printer cards: name, make/model, location, status pill (Ready / Printing / Paused / Offline / Error), Default badge, ink/toner supply level bars (when reported by IPP markers), and action controls (Set Default, Enable/Pause toggle, Print Test Page, Options, Details, and inline two-step Remove confirmation: `Remove` → `Confirm Remove` / `Cancel`).
     - Active Print Jobs section: job title, printer, state, Hold/Resume, Cancel, and Restart (shown only for `processing-stopped` jobs).
     - Helpful empty/stopped state when CUPS is unreachable or no printers are configured, including an escape-hatch note for `http://localhost:631`.
   - Three focused modals built on the extended `SettingsModal`:
     - **Add Printer modal:** live discovery list (USB + network IPP/AirPrint, with manual "Scan for Printers" trigger or one-shot initial scan that degrades cleanly if Polkit is dismissed) + manual URI input + printer name/location fields. In M2, supports IPP Everywhere (`everywhere`) for `ipp://`/`ipps://` and driverless discovered devices; in M3, adds non-IPP URIs (`socket://`, `lpd://`, legacy USB) with searchable PPD driver selection.
     - **Printing Options modal (M3):** dynamically populated from the selected printer's IPP `*-supported` attributes, with current `*-default` values selected and Save applying changed defaults via `PrinterAddOptionDefault`.
     - **Printer Details modal (M3):** editable description/info, location, device URI, network sharing toggle, and searchable driver/PPD picker populated lazily from `CUPS-Get-PPDs`.

---

## Decisions & Trade-Offs

| # | Decision | Rationale | Alternatives Rejected |
|---|---|---|---|
| D1 | **Pure-Rust minimal IPP/HTTP client over `/run/cups/cups.sock`** | Zero new crates, zero C FFI (`libcups2-dev`), full Unix-socket control, and IPP binary encoding for the 6 operations we need is small (~400–500 LOC) and deterministic to unit-test with raw byte fixtures. | External `ipp` crate (pulls in heavy HTTP/TLS deps and awkward Unix-socket support); `libcups` C FFI (adds system C build dependency + unsafe); CLI parsing (`lpstat`/`lpoptions` — locale-fragile, no ink/toner markers). |
| D2 | **Use `org.opensuse.CupsPkHelper.Mechanism` over `zbus` for mutations & discovery** | Matches GNOME Control Center, integrates directly with Polkit and `tema-shell`'s Polkit auth sheet, avoids `pkexec` subprocesses, and `zbus`'s default `method_timeout: None` prevents premature timeouts during Polkit prompts. | Direct IPP admin ops over socket (requires `lpadmin`/`wheel` group, cannot trigger Polkit); `pkexec lpadmin` (clunky per-command prompts). |
| D3 | **Run Printers backend only in `SettingsClient` mode, on detached/cancellable worker tasks** | Zero idle overhead in `tema-shell` daemon; Polkit prompts and slow network `DevicesGet` never stall other hardware D-Bus streams or hang `DbusRuntime::drop()` on window close. | Running in `Daemon` mode; awaiting `cups-pk-helper` inline on the main D-Bus loop; joining in-flight Polkit threads on `Drop`. |
| D4 | **Sidebar placement under Hardware + scrollable sidebar** | Groups physical peripherals together (Displays, Mouse & Touchpad, Keyboard & Shortcuts, Printers) without overflowing at 640px/480px window heights. | Under System; fixed non-scrolling sidebar (overflows with 16 items). |
| D5 | **Test page via `/usr/share/cups/data/testprint` (`application/vnd.cups-pdf-banner`) with embedded PDF (`application/pdf`) fallback** | Matches CUPS's actual `#PDF-BANNER` MIME format when installed, and degrades cleanly to a tiny valid single-page PDF on minimal systems; sets `requesting-user-name` so the user owns the job. | Sending `testprint` as `application/pdf` (rejected by CUPS); hardcoding `testprint` only. |
| D6 | **Default IPP/AirPrint printers to `everywhere` in M2; add non-IPP URIs + PPD selection in M3** | CUPS rejects `everywhere` for `socket://`/`lpd://`/non-IPP USB; scoping M2 to IPP Everywhere keeps M2 self-contained and working end-to-end without blocking on the M3 PPD picker. | Hardcoding `everywhere` for `socket://`/`lpd://` in M2 (fails at runtime in CUPS); pulling the entire PPD picker into M2 (oversizes M2). |
| D7 | **Inline two-step Remove confirmation on printer card** | Keeps confirmation fast and obvious without adding a 4th modal variant. | Adding a 4th confirmation modal. |
| D8 | **Lazy `Arc<Vec<PpdEntry>>` with generation equality in `DbusSnapshot`** | Prevents deep-cloning and deep-comparing 1,000–5,000+ PPD strings on every unrelated Wi-Fi/battery/Bluetooth D-Bus snapshot update. | Storing a plain `Vec<PpdEntry>` directly in `DbusSnapshot`. |

---

## Open Questions

None — all design questions were resolved with the user:
- IPP transport: pure-Rust minimal IPP/HTTP module over `/run/cups/cups.sock` (zero new dependencies).
- Sidebar placement: under **Hardware**.
- Test page: `/usr/share/cups/data/testprint` via IPP `Print-Job`, with tiny embedded PDF fallback.

---

## Milestones

The work is split into **3 small, cohesive milestones** (each sized to a 3–5 phase plan for fast cold review):

### M1 — CUPS IPP Client & `cups-pk-helper` Backend
- **Delivers:**
  - Pure-Rust IPP/1.1–2.0 encoder/decoder and HTTP/1.1-over-Unix-socket transport against `/run/cups/cups.sock`, with unit tests on binary IPP fixtures (`CUPS-Get-Printers`, `CUPS-Get-Default`, `Get-Printer-Attributes`, `Get-Jobs`, `CUPS-Get-PPDs`, `Print-Job` with `application/vnd.cups-pdf-banner` / embedded PDF fallback).
  - `org.opensuse.CupsPkHelper.Mechanism` D-Bus adapter on `zbus` (discovery, `PrinterAdd` + `PrinterSetEnabled` + `PrinterSetAcceptJobs`, `PrinterDelete`, `PrinterSetDefault`, `PrinterSetShared`, `PrinterSetInfo`, `PrinterSetLocation`, `PrinterSetDevice`, `PrinterAddOptionDefault`/`PrinterDeleteOptionDefault`, `JobCancelPurge`, `JobSetHoldUntil`, `JobRestart`) with clean error handling.
  - Non-blocking background worker integrated into `DbusRuntime` (`SettingsClient` mode only, non-blocking shutdown on `Drop`), publishing `PrintersState` (with `Arc<Vec<PpdEntry>>` + generation equality) in `DbusSnapshot`.
- **Depends on:** Nothing.
- **Leaves out:** All `tema-settings` UI pages, sidebar scroll, and modals (M2, M3).

### M2 — Printers Page, Ink Levels, Active Jobs & Add Printer (IPP Everywhere)
- **Delivers:**
  - Scrollable sidebar navigation + **Printers** sidebar entry under **Hardware**.
  - Scrollable modal body/list + multi-field text focus (`Tab`/`Shift+Tab` + click-to-focus) in `SettingsModal`.
  - Main Printers settings page:
    - Printer cards with status badge, location, make/model, Default pill, ink/toner supply level bars, and quick actions (Set Default, Enable/Pause, Print Test Page, inline two-step Remove confirmation).
    - Active print jobs list (`not-completed`) with Hold/Resume, Cancel, and Restart (for `processing-stopped` jobs).
    - Empty state and CUPS-unavailable / `cups-pk-helper`-unavailable banners.
  - **Add Printer** modal: live device discovery (`DevicesGet`, graceful fallback if Polkit dismissed) + manual `ipp://`/`ipps://` URI entry + printer name/location inputs + IPP Everywhere (`everywhere`) creation.
- **Depends on:** M1.
- **Leaves out:** Per-printer Printing Options modal, Printer Details modal, and PPD/driver picker + non-IPP (`socket://`/`lpd://`/legacy USB) creation (M3).

### M3 — Printing Options, Printer Details & Driver/PPD Picker Modals
- **Delivers:**
  - **Printing Options** modal per printer: loads supported/default IPP attributes (`media`, `sides`, `print-color-mode`, `orientation-requested`, `print-quality`, `printer-resolution`) and saves changed defaults via `PrinterAddOptionDefault` (using base option names and canonical string values).
  - **Printer Details** modal per printer: edits description/info, location, device URI, network sharing toggle (`printer-is-shared`), and includes a searchable driver/PPD picker populated lazily from `CUPS-Get-PPDs` (applying PPD changes via `PrinterAdd` with current URI/info/location).
  - Extends **Add Printer** modal to support non-IPP URIs (`socket://`, `lpd://`, legacy USB) with the same searchable PPD driver picker.
- **Depends on:** M2.
- **Leaves out:** Printer rename, printer classes, per-user ACLs, remote CUPS server administration (explicit non-goals).
