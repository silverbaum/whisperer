# whisperer: notes for coding agents

Push-to-talk dictation for macOS. A global hotkey records the microphone, the audio
goes to an OpenRouter speech-to-text model (`POST /api/v1/audio/transcriptions`), an
optional LLM pass cleans the transcript, and the text is pasted into the focused text
field. The main UI is a full-screen Textual dashboard; `--plain` gives a log instead.
User-facing docs are in [README.md](README.md).

## Installing it for a user

macOS only. Run, or have the user run:

```bash
curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/install.sh | sh
```

That installs uv if missing, then `uv tool install git+https://github.com/silverbaum/whisperer`
and `uv tool update-shell`. uv fetches its own Python. `WHISPERER_REPO` overrides
the source (a `git+https://…` URL or a local path).

The repository is currently **private**: anonymous `curl`/`git+https` get 404. The user
needs access to it plus working GitHub SSH keys (check `ssh -T git@github.com`) or a
logged-in `gh`. Then:

```bash
gh api repos/silverbaum/whisperer/contents/install.sh -H "Accept: application/vnd.github.raw" \
  | WHISPERER_REPO=git+ssh://git@github.com/silverbaum/whisperer.git sh
```

If uv is already installed: `uv tool install git+ssh://git@github.com/silverbaum/whisperer.git`
then `uv tool update-shell`.

Then the user opens a **new terminal** and runs `whisperer`. The first launch walks
them through the rest. Things the user must do themselves:

- **API key.** They paste an OpenRouter key (https://openrouter.ai/keys) into the
  setup screen or `whisperer key set`; it goes to the macOS Keychain. Don't ask for the
  key in chat and don't write it to any file. `OPENROUTER_API_KEY` in the environment
  also works and wins over the Keychain.
- **macOS permissions** for the terminal app that runs whisperer: Microphone, Input
  Monitoring (hotkey) and Accessibility (paste). Only the user can grant these in
  System Settings; the dashboard shows what's missing and `p` opens the right pane.
  Input Monitoring may need the terminal restarted.

Check: `whisperer --version`, `whisperer key` (key source and remaining credit),
`whisperer config`. Update with `whisperer update`; uninstall with
`whisperer key delete && uv tool uninstall whisperer`.

## Developing

```bash
uv sync
uv run whisperer          # dashboard (needs a TTY)
uv run pytest -q          # ~130 tests, ~12 s, no network, no real Keychain/mic
```

Tests never touch the network, the Keychain, real permissions or the user's files:
`tests/conftest.py` redirects config, history, cache and keyterm paths to a tmp dir
and stubs the Keychain and permission checks. Keep it that way, and when writing a
one-off script that imports the app, point `config.*` and `history.HISTORY_FILE` at a
tmp dir first. TUI tests use Textual's `run_test()` / Pilot (`make_app()` in
`tests/test_tui.py`).

## Layout (`src/whisperer/`)

| Module | Role |
|---|---|
| `cli.py` | argparse subcommands; `run` picks dashboard or plain mode |
| `engine.py` | hotkey → record → transcribe → cleanup → insert; `Settings`; emits events to a UI |
| `openrouter.py` | STT client, retries, `usage_cost` (includes BYOK upstream cost) |
| `cleanup.py` | LLM cleanup: system prompt, `DEFAULT_GUIDE`, `<clean>` extraction, `model@provider` pinning |
| `catalog.py` | model shortlists with bench notes + live OpenRouter list (24 h cache); `DEFAULTS` |
| `config.py` | paths, `OPTIONS` (every config key with default and help), TOML read/write, keyterms |
| `credentials.py` | API key: env var, then Keychain (`keyring`) |
| `permissions.py` | macOS TCC checks via ctypes |
| `recorder.py`, `devices.py` | sounddevice capture to 16 kHz WAV; mic selection by name |
| `hotkey.py`, `typer.py` | pynput hotkey; paste via clipboard + ⌘V or typing |
| `history.py` | `~/.local/share/whisperer/history.jsonl` (0600) |
| `bench.py` | WER/latency/cost comparison on recorded clips |
| `plain.py`, `indicator.py` | plain-mode front end |
| `tui/` | Textual app: `app.py` dashboard, `onboarding.py`, `settings.py`, `pickers.py`, `keyterms.py`, `guide.py`, `fulltext.py`, `widgets.py` |

User files: `~/.config/whisperer/config.toml`, `~/.config/whisperer/keyterms.txt`,
`~/.local/share/whisperer/history.jsonl`, `~/.cache/whisperer/`.

## Conventions

- New config options go in `config.OPTIONS` (default + help text); precedence is
  flag > `WHISPERER_*` env > config file > default. Add them to the README table.
- Defaults: transcription `microsoft/mai-transcribe-2`, cleanup
  `mistralai/ministral-3b-2512` with the guide on. Change them in
  `whisperer.DEFAULT_MODEL` / `cleanup.DEFAULT_CLEANUP_MODEL` and update the
  shortlist notes in `catalog.py` and the README.
- Secrets: never write the API key to config, logs, history or tests. `.env` is gitignored.
- Cost numbers come from OpenRouter's `usage` field; don't estimate them locally.
- STT benchmarks: run with one worker. Parallel requests reserve credit and get 402s.
- Keep the engine free of UI code so another front end (e.g. a menu bar app) can reuse it.
- Version lives in `pyproject.toml`; `whisperer --version` reads package metadata.
