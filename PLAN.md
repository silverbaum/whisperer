# dotapp: friend-ready whisperer

Goal: someone who can use a terminal (or a coding agent), but has never heard of uv,
can install whisperer with one pasted line, type `whisperer`, get walked through
setup, and change models and cleanup without touching a TOML file.

## Decisions

| Topic | Decision |
|---|---|
| Form factor | Full-screen terminal dashboard now. The core is kept separate from the UI so a menu bar `.app` can wrap it later. |
| Platform | macOS only. |
| Stack | Stay on Python and add [Textual](https://textual.textualize.io). Existing audio, hotkey, OpenRouter, cleanup and bench code is reused. |
| API key | First-run wizard stores it in the macOS Keychain (`keyring`). `OPENROUTER_API_KEY` still wins if set. Never stored in `config.toml`. |
| Model pickers | Curated shortlist first (bench results, price, a short note), then a searchable list of every OpenRouter model, fetched live. |
| Extras in scope | First-run onboarding and transcript history. Hotkey rebinding and start-at-login are out of scope. |
| Install | See below. |

## Installing without knowing uv

Your friend doesn't need to understand uv; it just needs to be on the machine. uv is a
single binary that also downloads the right Python, so nothing else is required.

1. **One pasted line (primary).** The README starts with:
   ```
   curl -LsSf https://raw.githubusercontent.com/<you>/whisperer/main/install.sh | sh
   ```
   `install.sh` is short and readable. It installs uv with Astral's official
   installer if it's missing, runs `uv tool install git+https://github.com/<you>/whisperer`,
   puts `whisperer` on the PATH (`uv tool update-shell`), and says "open a new
   terminal and type `whisperer`". The README also shows the two commands it runs,
   for people who would rather not pipe a script into a shell.
2. **Coding agent.** A short "Install with a coding agent" section with a sentence
   to paste into Claude Code or a similar agent. It points to the same two commands.
3. **Updating.** `whisperer update` (wraps `uv tool upgrade whisperer`), so nobody
   has to remember uv.
4. **No terminal at all.** That's the later `.app` (built with Briefcase or py2app,
   signed and notarized). It's out of scope here, but the engine/UI split below is
   what makes it possible.

## Architecture

```
whisperer/
  engine.py       NEW  Dictation controller: hotkey → record → transcribe → cleanup → insert.
                       Emits events (state, mic level, transcript, cost, error).
                       Used by the TUI, the plain log mode, and later the .app.
  credentials.py  NEW  API key lookup: env var, then Keychain. Save, delete, and
                       check a key against GET /api/v1/key.
  catalog.py      NEW  Curated STT and cleanup shortlists plus a live OpenRouter list,
                       cached for 24 h in ~/.cache/whisperer.
  history.py      NEW  history.jsonl in ~/.local/share/whisperer: time, raw text,
                       cleaned text, models, seconds, cost.
  permissions.py  NEW  macOS checks: microphone (open a stream), Accessibility
                       (AXIsProcessTrusted), Input Monitoring (IOHIDCheckAccess), via
                       ctypes; opens the right System Settings pane.
  tui/            NEW  Textual app: dashboard, picker screens, onboarding screen.
  cli.py          `whisperer` opens the TUI; `whisperer run --plain` is today's log
                  mode. Other subcommands stay.
  openrouter.py, cleanup.py   get the key from credentials.py; otherwise unchanged.
  recorder.py, hotkey.py, typer.py, devices.py, config.py, bench.py   unchanged.
```

The hotkey listener (pynput) keeps its own thread. The engine sends events to
Textual with `app.call_from_thread`. Settings changed in the TUI go through
`config.set_value`, so `config.toml` stays the single source of truth and the CLI
sees the same values.

## Dashboard

```
 whisperer ─────────────────────────────────────────────────────────────
  Model    microsoft/mai-transcribe-2          m change
  Cleanup  on · openai/gpt-6-luna (low)        c toggle · C model
  Mic      MacBook Air Microphone              d change
  Hotkey   ctrl+alt+space (toggle)
 ───────────────────────────────────────────────────────────────────────
     ● recording 3.2s  ▁▂▅▇▆▄▂▁▃▆▇▅▃
     (idle: "press ctrl+alt+space"  ·  ⠋ transcribing…  ·  ⠋ cleaning up…)
 ───────────────────────────────────────────────────────────────────────
  History                                              enter copy · p paste
  12:41  Rengasvaihto. Ja pitäskö meidän hakea ne pyörät…   $0.0008
  12:39  So I think we should push the release to Thurs…    $0.0006
 ───────────────────────────────────────────────────────────────────────
  last $0.0008 · session $0.0031 · today $0.012          s settings · q quit
```

## Phases

Each phase ends in a working state and a commit.

1. ✅ **Engine extraction.** Move the run loop out of `cli.py` into `engine.py`, with
   events. Rebuild `--plain` mode on it (same output as now, plus a transcribing
   spinner). This is the risky refactor, so it comes first, with tests.
   Done: `engine.py` (Settings, events, Engine with injectable parts),
   `plain.py` (log front end), `indicator.StatusLine` (meter + spinners),
   30 pytest tests. `run` and `transcribe` use the engine; `record` and
   `bench` are unchanged.
2. ✅ **Credentials and catalog.** Keychain storage, key check, curated and live model
   lists with caching. CLI: `whisperer key set|delete|status`.
   Done: `credentials.py` (env > Keychain via `keyring`, check against
   /api/v1/key), `catalog.py` (curated notes, prices normalised to $/hour of
   audio, 24 h cache with stale/offline fallbacks), `whisperer models
   [--cleanup] [--all] [-s]`, 54 tests.
3. ✅ **Dashboard.** Textual app: status panel, animated state widget (level meter,
   spinners), cost footer, model, cleanup and mic pickers, settings screen for the
   remaining options.
   Done: `tui/` (app, widgets, pickers, settings). `whisperer` opens it when run
   in a terminal, `--plain` keeps the log. Settings save to config.toml; hotkey
   changes restart the listener live. Spike confirmed pynput + Textual coexist.
   15 Pilot tests (69 total). Still to check by hand: the real hotkey and paste.
4. ✅ **History.** JSONL log, history panel, copy and re-paste.
   Done: `history.py` (JSONL, mode 0600, trimmed to the new `history_size`
   setting, 0 = keep none), saved history shown on start with date/time, copy
   (enter/y), copy raw (r), delete (x), "today" cost, size in the settings
   screen, plain mode saves too, `whisperer history`. Re-paste became copy:
   pasting from the dashboard would land in the terminal itself.
   tests/conftest.py now isolates config, history, cache and Keychain for
   every test. 91 tests.
5. ✅ **Onboarding.** First launch with no key or incomplete setup: key (with a link to
   openrouter.ai/keys, checked live), mic, permission checks with "Open System
   Settings" buttons, a test dictation.
   Done: `permissions.py` (ctypes checks for Accessibility, Input Monitoring,
   Microphone; names the host terminal app; triggers the system prompts),
   onboarding screen on first run or `whisperer setup`. Rule from the user:
   permissions are mentioned only while missing, zero clutter once granted
   (dashboard warning line + hidden `p` key; plain mode prints one line only if
   needed). Without Accessibility the text stays on the clipboard; pure-silence
   recordings are flagged and not sent. The "test dictation" step is the
   dashboard itself. 109 tests.
6. ✅ **Packaging.** `install.sh`, `whisperer update`, README, version number.
   Done: `install.sh` (uv if missing, `uv tool install`, `update-shell`; tested
   against a throwaway HOME), `whisperer update` / `--version`, version 0.2.0,
   README rewritten as plain reference docs (user preferred that over a
   friend-first tone). Also: history rows are one line with the cost always
   visible, `v` shows the full text; default cleanup model is now
   `amazon/nova-micro-v1`. Still open: the repo URL in `install.sh`/README
   assumes github.com/silverbaum/whisperer, and a run on a clean macOS account.

## Testing

There are no tests yet. Add pytest for the pure parts (catalog parsing, cleanup
tag extraction, config, history, credentials with a fake keyring). Add Textual
`Pilot` tests for the dashboard and onboarding, with the engine stubbed out.
Hotkey, paste and real permissions still need a manual check on the Mac.

## Risks and open points

- macOS permissions belong to the terminal app (Terminal, iTerm…), not to
  whisperer. Onboarding has to explain this clearly. Only the later `.app` fixes it.
- `pynput` and Textual both use the terminal and threads. Phase 3 starts with a
  spike to check that hotkeys still fire while Textual owns the screen.
- The curated model notes come from one person's Finnish/English bench. They
  should be labelled as such.
- `.claude/` (where this worktree lives) should go in `.gitignore`.
