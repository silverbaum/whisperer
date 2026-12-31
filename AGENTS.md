# whisperer: notes for coding agents

Push-to-talk dictation for macOS, one native program in Rust. A global hotkey records the
microphone, the audio goes to an OpenRouter speech-to-text model (`POST
/api/v1/audio/transcriptions`), an optional LLM pass cleans the transcript, and the text is
pasted into the focused text field. The main UI is a full-screen dashboard (ratatui);
`--plain` gives a log instead. User-facing docs are in [README.md](README.md). Versions up to
0.9.2 were a Python program with the same behaviour and files (tag `v0.9.2`).

## Installing it for a user

macOS only. The repository is **private**, so the README's anonymous curl command
returns 404 before the installer can run. The user's GitHub account needs access.
Use the [GitHub CLI](https://cli.github.com) if signed in with that account.

```bash
gh api repos/silverbaum/whisperer/contents/scripts/install.sh -H "Accept: application/vnd.github.raw" | sh
```

Alternatively, use an SSH key registered to that account.

```bash
git clone --depth 1 git@github.com:silverbaum/whisperer.git /tmp/whisperer && sh /tmp/whisperer/scripts/install.sh
```

The installer falls back to git if anonymous release downloads fail. It downloads
the newest release for this Mac, checks its SHA-256, puts the program in
`~/.local/bin/whisperer` (`WHISPERER_BIN_DIR` to change), removes an older whisperer installed with
uv, points Claude's MCP registration at the new program if it named the old one, and adds the
folder to PATH if needed. `WHISPERER_VERSION=vX.Y.Z` picks a release. `WHISPERER_REPO` builds from
source with cargo instead (`git+URL[@tag]` or a local folder).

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
- **Keychain access.** macOS may ask whether whisperer may use the saved key, also after an
  update; they choose Always Allow.

Check: `whisperer --version`, `whisperer key` (key source and remaining credit),
`whisperer config`. Update with `whisperer update` (or Settings → Version); uninstall with
`whisperer key delete && rm ~/.local/bin/whisperer` (`uv tool uninstall whisperer` if `uv tool list` has it).

## Developing

```bash
cargo run                     # dashboard (needs a TTY)
cargo test                    # ~815 tests, ~10 s, no network, no real Keychain/mic
cargo clippy --all-targets && cargo fmt
sh scripts/test-install.sh    # install.sh and uv_package.py, with fake curl, uv, git and cargo
```

Needs only the Command Line Tools and Rust (`rust-version` in `Cargo.toml`). Tests never touch the
network, the Keychain, real permissions or the user's files. What reaches outside is behind a
trait that tests replace: `openrouter::Http` (one HTTP request; `openrouter::fake::FakeHttp` records
them) and `Remote` (the API calls), `engine::{World, Mic, Listener}`, `credentials`' store,
`meeting::capture::Capture`, `tui::system::System`. Files go where `config::Paths` says, and tests give
it a temporary directory. Keep it that way; to try the real program without touching your own
files, set `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_CACHE_HOME`. Dashboard tests drive the whole app
with keys and clicks and read the screen as text (`tui/testing.rs`, `tui/tests.rs`).

Sleep, a closing terminal, real ⌘V, the event tap and real audio devices are not covered by
tests; try them by hand after changing `hotkey.rs`, `typer.rs`, `recorder.rs`, `meeting/capture.rs`,
`meeting/tap.rs` or `tui/runner.rs`. `cargo run --example capture -- [SECONDS] [MIC]` runs the meeting capture alone and prints
loudness and alignment (nothing is saved or sent); run it from a terminal that has the permissions.

## Layout (`src/`)

| Module | Role |
|---|---|
| `cli/` | clap arguments (`args.rs`) and subcommands; `run.rs` picks dashboard or plain mode; `record.rs`; `tty.rs` (prompts) |
| `engine.rs` | hotkey → record → transcribe → cleanup → insert; `Settings`; emits `Event`s to a UI |
| `world.rs` | the engine's real network, keyboard and clipboard |
| `openrouter.rs` | HTTP (ureq), STT and chat requests, retries, `usage_cost` (includes BYOK upstream cost) |
| `cleanup.rs` | LLM cleanup: system prompt, `DEFAULT_GUIDE`, `<clean>` extraction, `model@provider` pinning |
| `catalog.rs` | model shortlists with bench notes + live OpenRouter list (24 h cache) |
| `config.rs` | paths, `options()` (every config key with default and help), TOML read/write, keyterms |
| `credentials.rs` | API key: env var, then Keychain (read once per process) |
| `permissions.rs` | macOS privacy permissions: check, ask, open the settings pane |
| `recorder.rs`, `devices.rs` | macOS AudioQueue (AudioToolbox) capture to 16 kHz WAV; live CoreAudio HAL mic selection |
| `audio.rs`, `sounds.rs` | upload formats and silence trimming; start/stop/error sounds |
| `hotkey.rs`, `typer.rs` | hotkey from an event tap; paste via clipboard + ⌘V or typing |
| `history.rs` | `~/.local/share/whisperer/history.jsonl` (0600) |
| `bench.rs` | WER/latency/cost comparison on recorded clips |
| `plain.rs`, `indicator.rs` | plain-mode front end |
| `update.rs` | self-update from GitHub releases |
| `meeting/` | `whisperer meetings start`: `capture.rs` (mic + system audio: threads, reopening devices, resampling), `tap.rs` (system audio from a Core Audio process tap), `chunker.rs`, `channels.rs` (who is on the mic, who on the call), `pipeline.rs` (diarized STT per chunk), `voices.rs` (the same speaker across chunks, by voice), `speakers.rs` (labels, render; matching by text as the fallback), `summary.rs`, `cleanup.rs` (transcript cleanup), `store.rs` (meeting folders), `labels.rs` (names and "You", samples per speaker; UI- and capture-free), `query.rs` (read-only queries: list, transcript turns, notes, fuzzy search), `mcp.rs` (stdio MCP server over `query`), `mcp_install.rs` (register with Claude), `session.rs` (UI-free: run a meeting in a child process, for the dashboard), `cli.rs` (recording, `finalize`, `meetings`) |
| `tui/` | dashboard: `runner.rs` (the terminal and the main loop), `app.rs` (dashboard screen, dispatch), `ui.rs` (canvas, keys, form and text widgets), `widgets.rs`, `views.rs` (status box), `system.rs` (what screens may do to the outside), `onboarding.rs`, `settings.rs`, `meeting_settings.rs`, `speakers.rs` (name a meeting's speakers), `pickers.rs`, `keyterms.rs`, `guide.rs`, `fulltext.rs`, `meetings.rs` (recording bar, list, details) |

`pyproject.toml` and `scripts/uv_package.py` are only for installs of 0.9 and older, which update with `uv tool
install --force git+URL@newest-tag`: that gets them the native program from the tag's `dist/`, packed as a wheel. uv
removes the old version before it builds a package, but after it has read the metadata, so the whole build has to
happen for the metadata (see the script); then a failed upgrade leaves the old version (checked with uv 0.4.30,
0.7.22, 0.9.30 and 0.14.0). Keep both until nobody has a Python version.

User files: `~/.config/whisperer/config.toml`, `~/.config/whisperer/keyterms.txt`,
`~/.local/share/whisperer/history.jsonl`, `~/.cache/whisperer/`.

## Conventions

- New config options go in `config::options()` (default + help text); precedence is
  flag > `WHISPERER_*` env > config file > default.
- Defaults: transcription `microsoft/mai-transcribe-2.5`, cleanup
  `openai/gpt-6-luna` with the guide on. Change them in
  `lib.rs` (`DEFAULT_MODEL`) / `cleanup::DEFAULT_CLEANUP_MODEL` and update the
  shortlist notes in `catalog.rs` and the README.
- Secrets: never write the API key to config, logs, history or tests. `.env` is gitignored.
- Cost numbers come from OpenRouter's `usage` field; don't estimate them locally.
- STT benchmarks: run with one worker. Parallel requests reserve credit and get 402s.
- Keep the engine free of UI code so another front end (e.g. a menu bar app) can reuse it.
- The dashboard draws on the main thread only; other threads send it a `tui::Message`. Nothing slow
  (network, Keychain, CoreAudio) runs there.
- Version lives in `Cargo.toml`. `whisperer --version` must print
  exactly `whisperer X.Y.Z`: the installer, the updater and the release script compare it.
  Releases are `vX.Y.Z` tags with a GitHub release, made by `scripts/release.sh patch|minor|major|X.Y.Z` from a
  clean main with `gh` logged in: tests, then the commit subjects since the last tag open in the git editor as
  release notes, with chore/build/ci/docs/test/style and README/AGENTS.md commits commented
  out; empty notes cancel with nothing changed. Then it sets the version, builds for Apple silicon (and Intel if
  the `x86_64-apple-darwin` target is installed), commits "Release X.Y.Z", makes an
  annotated tag with the notes (on a commit of its own beside main that adds the programs in `dist/`, about 5 MB per
  release, for everyone who can't download the release: 0.9 and older, and private access through git), and asks before `git push --atomic origin main vX.Y.Z` and
  `gh release create` with `whisperer-<target>.tar.gz` and its `.sha256`.
  Pushing main without a tag ships nothing. `WHISPERER_SIGN_IDENTITY` signs the program; without it the
  signature is ad hoc and differs in every build, so the Keychain asks again after an update.
- Self-update (`update.rs`): the newest `vX.Y.Z` release from GitHub's API (drafts and prereleases
  skipped) or, if that is refused (private repository, rate limit), the newest tag through git, over HTTPS (with
  gh's login if there is one), then SSH. Download,
  SHA-256, `--version` of the new program, then an atomic rename over the installed file. The
  running process keeps the old version until restarted; there is deliberately no restart
  offer. A copy in a cargo build folder gets `git pull && cargo build --release` advice instead.
- `tap.rs` looks up the process tap functions (macOS 14.2+) at run time, so dictation works on older macOS. Don't link to them.

## Behaviour details

Things the README leaves out because the UI explains them or few users need them.

**Config.** `~/.config/whisperer/config.toml`, created on first save with every option
commented. `whisperer config` shows effective values and where each came from;
`config set KEY VALUE`, `config unset KEY`, `config edit`. All keys and defaults are in
`config::options()`; notable ones: `language` (ISO-639-1, default auto), `hotkey` (pynput
syntax, e.g. `<f13>`), `mode` (`toggle`/`hold`), `insert` (`paste` restores the
clipboard on a 0.3 s timer off the worker thread, skipped if something
was copied meanwhile; or `type`). Only common formats are saved (`typer.rs`:
plain text, RTF, HTML, URLs, file URLs, and one image format only for items without
text), because apps often create clipboard data on request and fetching an exotic
format (a PDF or bitmap of an Excel range) would delay the paste. Other options: `history_size` (0 keeps none and deletes the file), `max_record_seconds` (default 600; 0 disables the auto-stop cap),
`save_dir` (keep every clip, saved before transcription, with a draft transcript),
`prompt`, `keyterms`, `cleanup_*`, `draft_model`/`bench_models`. Enum options carry
`choices`; a bad value in config.toml is ignored with a warning (`config::problem`) and
`config set` refuses it. In the dashboard, `SettingsScreen` validates `hotkey` (`Combo::parse`),
`max_record_seconds` and `history_size` inline on Save (keeping the modal open and preserving edits
rather than silently reverting; blank numeric fields are rejected instead of turning into `0`), and
notifications move to a reserved strip above the footer (`ui::draw_toast_strip`, one row for short
messages and wrapping up to a fifth of the screen height for long errors) whenever a
modal is open, with `Ctrl+G` dismissing the newest notification globally. Config and `keyterms.txt` writes resolve symlinks first and use sibling temp files + rename (`util::write_atomic`) so symlinked dotfiles stay intact.

**Reliability.** Each dictation runs on a frozen copy of `Settings`. Clips are written
0600 in 0700 directories with millisecond names that never overwrite. When transcription
fails, the audio is kept in `~/.local/share/whisperer/failed/` (or `save_dir`), the
error names the file, and in the dashboard `Shift+R` (`Engine::retry_last_failed`) re-queues
it with current settings, copying the result to the clipboard instead of inserting into the
terminal (reusing the same failed file on repeat failures and clearing `last_failed` only
when that clip succeeds).
STT requests scale their timeout to clip duration (`openrouter::stt_timeout`: `min(25 + 0.5*s, 120)` s).
`hotkey.rs` reads each `CGEvent`'s own modifier flags on a listen-only event
tap and enforces exact modifier matching so dropped key-ups (sleep, Secure Input) don't stick
and fast presses/macros aren't missed. A letter matches whatever the modifiers make it type, and the tap
is turned on again if macOS disables it (after a slow callback).
Saving clips, drafts or cleanup can only warn, never block the
paste. Esc / `Engine::cancel` discards results (including cancelling a `start()` still in flight; the HTTP request may still finish and be
billed); jobs carry an epoch so a cancel can't miss one the worker just took. Every microphone call runs on one audio thread (`whisperer-audio`, a command
queue); the hotkey and Esc only post to it, and the engine lock is never held across a
CoreAudio call. Capture uses macOS `AudioQueue` (`AudioToolbox`) and live CoreAudio HAL queries (PortAudio's
`Pa_StopStream` deadlocked, PortAudio #1174, when FaceTime or other audio was active): `AudioQueue`
delivers buffers on its own non-realtime internal thread and lets CoreAudio resample to
16 kHz without touching hardware sample rates. The start/stop deadlines (10 s / 4 s)
remain as a safety net; an abandoned queue is leaked on purpose (`Recorder::abandon`), since CoreAudio
might still call back into it. Only one
`whisperer run` at a time (`~/.cache/whisperer/run.lock`). STT and cleanup share one
keep-alive connection pool (`UreqHttp`). When the terminal is closed the dashboard quits: crossterm would read
the dead terminal in an endless loop, so `runner.rs` checks for that before every read (`hung_up`).

**Models.** `whisperer models [--cleanup] [--all] [-s WORDS] [--refresh]`; lists are
cached 24 h in `~/.cache/whisperer`. Sound-event tags (`[pause]`) and control tokens
(`<|speaker:0|>`) are stripped from transcripts. Append `@provider` to a cleanup or
transcription model (e.g. `openai/gpt-oss-20b@groq`, `openai/whisper-large-v3-turbo@groq`)
to pin one OpenRouter provider with no fallback (`provider.order`, `allow_fallbacks:
false`). The STT endpoint can't sort providers; only Whisper and Parakeet have more
than one (`GET /models/{id}/endpoints` lists them with per-second price and uptime).
`cleanup_routing` (Settings → Cleanup provider) sorts cleanup providers: `auto`
(OpenRouter's default routing, no `provider` field), `latency`, `price`, or `balanced`
(`sort: price` with preferred p50 throughput ≥ 100 tok/s and p90 latency ≤ 1.5 s;
preferences, not filters). A pinned `@provider` wins. `:nitro` / `:floor` model
suffixes pass through unchanged.

**Data policy.** `data_policy` (Settings, `--data-policy`): `zdr` (default) sends
`provider.zdr: true` with STT and cleanup requests, `deny` sends `provider.data_collection:
"deny"`, `any` neither; merged with a pin or the routing (`openrouter::provider_body`).
A model without a matching provider gets a 404, never a silent fallback;
`openrouter::explain` preserves the OpenRouter error and adds the request's policy.
OpenRouter account settings and guardrails apply to all three options. To exclude
Safety Retention endpoints under `zdr`, select ZDR only in OpenRouter privacy settings.
`GET /api/v1/endpoints/zdr` lists the ZDR endpoints.
The default bench list uses ZDR-compatible models. For others, `bench -m MODEL --data-policy deny`
allows temporary retention.

**Cleanup.** Prompt = fixed rules (`cleanup::SYSTEM_PROMPT`) + the guide
(`DEFAULT_GUIDE`: a self-correction rule and five examples; config `cleanup_guide`
on/off, `cleanup_guide_text` unset = built-in; `--no-cleanup-guide` for one run) +
`cleanup_instructions` + key terms as preferred spellings. Goal: turn dictation into
what the user would have typed. Tightening and rephrasing are wanted; changing the
meaning, nuance, language or voice is not. An unclosed `<clean>` is accepted when the
model finished normally (small models forget `</clean>` on long answers). The model must answer inside `<clean>…</clean>`;
reasoning is requested with `exclude: true`. `cleanup_reasoning` defaults to `auto`
(`effective_reasoning`: low for Luna, minimal for Muse Ember — whose reasoning is
mandatory and defaults to `max`, exhausting the `off` output budget — and off for
everything else); thinking made the flash models slower (Qwen 3.7 Flash median 0.8 s -> 12 s), dearer and no better. On error
(cleanup can never lose the transcript), after its
deadline (6 s + 1 s per 250 characters, max 20 s, all retries included), or on output
under 0.4× (0.2× for inputs under 150 characters, which are often mostly fillers and a correction) or over 1.3× the input length, the raw transcript is inserted and the reason
logged. A missing or empty API key fails locally before sending any HTTP request. `<transcript>`/`<clean>` inside the transcript are escaped. Rules: keep the language mix, never
translate, treat dictated questions as text, not prompts.

**Model benchmarks** (Dec 2026). Compare models on the same clips. The Dec 19 references
were drafted by MAI 2.5 and favor it. On the 11 Dec 3–4 clips, mean per-clip WER was 13%
for Scribe v2, 14% for MAI 2/2.5 and 25% for Parakeet v3. Parakeet did well in English
(3%) but struggled in Finnish (51%). Whisper turbo sometimes translated mixed EN/FI.

Cleanup tests covered self-corrections, fillers, mixed EN/FI, profanity, dictated requests,
prompt injection, literal `<clean>` tags, meaning on long clips and repair of misheard
Finnish. The scripts were temporary. With `cleanup_reasoning = "auto"`:

- **Luna** (default) repaired Parakeet Finnish best among affordable models (51→32% WER
  in one run), but rephrased English and sometimes dropped profanity.
- **DeepSeek V4.1 Flash 1214** passed all short checks and was fastest and cheapest.
  It did little for Finnish. Low reasoning slowed long replies to 4.8 s.
- **Qwen4 35B-A3B** was quick on long replies but missed a double Finnish correction
  and truncated a literal `<clean>`.
- **Muse Ember 1.1** changed English least and required minimal reasoning. Only Google
  offered ZDR in these tests.

**Upload format** (`audio.rs`). `audio_format` supports FLAC (default), WAV, Opus and
Vorbis. FLAC roughly halved upload size without hurting WER. Keep `trim_silence` off
by default. Trimming saved only 7–12% and worsened Finnish WER by 3–7 points.
Compare with `bench --audio-format` and `--trim`.

Only 16-bit mono WAVs are converted. Encoding errors warn and send WAV. A 400 on
compressed audio retries as WAV. If that succeeds, use WAV for that model for the
rest of the session. Other input files pass through unchanged.

**Key terms.** From `keyterms.txt` (`#` at line start or after a space is a comment, so C# works), the `keyterms` config list and
`--keyterm`/`--keyterms-file`. Sent to STT as `keyterms`; if a provider answers 400,
whisperer retries without them and warns each time. `use_keyterms` (switch on the key
terms screen, `--no-use-keyterms`) turns them off for both STT and cleanup. `whisperer keyterms [list|edit|path]`.
Whisper and Parakeet models reject key terms. A/B with synthetic EN/FI clips and four invented names: MAI 2, MAI 2.5, Scribe v2,
Azure LLM Speech and AssemblyAI Universal all went from 1–4/5 to 5/5.

**Sounds** (`sounds.rs`, played with `afplay`). Start is a generated two-note rising chime
cached in `~/.cache/whisperer/sounds/`; stop is Pop, error Basso. The old start sound (Tink,
all its energy in 100 ms) was inaudible on idle Bluetooth headphones, which drop the first
~0.1–0.3 s while the link wakes. So when CoreAudio says the default output is Bluetooth and
not already running, the chime gets 0.3 s of -66 dBFS noise first.

**Microphone.** `whisperer devices [list|select|set NAME|N|clear]` (N = number in the list), `-d NAME` per run.
Stored by name; if unplugged, falls back to the system default and switches back when
it returns. In the dashboard, `devices::watch_inputs` registers CoreAudio HAL listeners
(device list and default input, on HAL's own thread) and
debounces updates to keep the Mic row live without polling. In `MicPicker`, an unplugged configured
mic stays visible as its own focused `(not connected)` row (with System default marked `· in use`) so
Enter preserves it without overwriting config, and selection follows device identity across refreshes. Bluetooth headset mics drop to
call quality, so the built-in mic is often better.

**History.** `history.jsonl` (mode 0600) stores raw and cleaned text, models, duration
and cost, trimmed to `history_size`. Since Dec 2026 also timings in seconds (`queue_s`,
`stt_s`, `cleanup_s`, `insert_s`, `total_s` from end of recording to paste),
`cleanup_outcome` (`changed` / `unchanged` / `fallback: reason`) and `cleanup_provider`
(from the chat response's `provider`; the STT response doesn't report one, so
`stt_provider` is usually empty). Older entries load with these as None.
`whisperer history [-n N] [--raw] [--clear] [--path] [--stats]`; `--stats` prints median
and p95 per stage, per model/provider, and the cleanup fallback rate. The dashboard shows
"last $x in 1.4s" and the details view (v) the per-stage breakdown.

**Meetings** (`meeting/`; macOS 15+). `whisperer meetings start` captures the mic with an `AudioQueue` (`recorder::Stream`, as
dictation) and system audio with a global Core Audio process tap (`tap.rs`). Screen Recording is a meeting-only permission
(`Permission::ScreenRecording`, not in `permissions::DICTATION`, so dictation never asks). `meeting.lock` allows one meeting at a
time. It was ScreenCaptureKit until Dec 2026, which left out FaceTime and iPhone calls (played by the daemons `avconferenced` /
`callservicesd`) and could leave macOS recording the screen. Measured on macOS 26.7.3 (Dec 29 2026) before the switch:
- A global tap hears FaceTime, on loudspeakers and on a Bluetooth headset in 16 kHz call mode, without gaps.
- The tap is an input of a private aggregate device, which needs a real output device as its clock. `devices::clock_outputs()` ranks non-aggregate output candidates (built-in speakers first, not headphones
  in the jack, a device of their own that goes when unplugged), whatever
  is being listened to: switching outputs during a call caused no gap and needs no reopening. Drift against the host clock was
  0.5 ms in 2 min; the chunker absorbs it. On a duplex clock device, `configure_stream_usage` disables the clock's input streams and `on_io` validates the callback's input buffer layout before reading the trailing tap buffers; if all clock candidates fail, a tap-only aggregate is tried as a fallback. `on_io` checks `stopped` before touching output buffers, and `Tap::drop` drains `in_flight` callbacks before destroying the aggregate device and tap (freeing `Context`/`Ring` cleanly unless the 200 ms drain times out).
- Screen Recording is enough for a tap: it worked from Ghostty, which has no `NSAudioCaptureUsageDescription` (nor have Terminal and
  Zed; VS Code and Rex do) and was never asked about system audio. Without either permission a tap is reported to succeed and deliver zeros.
- A silent call is about -141 dB, not zero, but an app with an output running can deliver exact zeros for long. So `Health::deaf`
  only warns if apps have been playing for 30 s in all and nothing but zeros has come since the recording began. The advice names the
  permission, once then and once more at the end (whoever is on a call isn't looking at the terminal).
- The first buffer of an `AudioQueue` has no host time.

CoreAudio's callbacks never wait for another thread (`tap::on_io` is lock-free and allocation-free into an SPSC ring buffer drained by `whisperer-tap`, and `Source`'s health state is atomic); one thread feeds the chunker, which encodes and writes finished chunks; a third
(`Keeper`) opens the devices and looks at them every second (with a watchdog that flags `UNRESPONSIVE` after `HUNG_AFTER` = 10 s if a CoreAudio open/close call hangs, and ends capture after `DEAD_AFTER` = 30 s if neither side has delivered audio). It reopens a side that is dead (including an `AudioQueue` that stopped running or a tap whose sub-tap or clock subdevice detached), has changed its rate or has delivered nothing for 5 s
(a tap also after 10 s of zeros while an app plays, see below),
and moves the mic to the chosen device when it is there (also if it was away at the start), else to the system default. A mic
that works stays open until the better one has opened; one that opens but delivers nothing is passed over for a minute.
If the chosen mic can't be opened at the start, the default is used and `meetings start` says so. A mic that delivers only zeros for 30 s is
probably muted: that is shown (`Health::mute`) but the mic is kept, since whoever muted it doesn't want another one on. The
recording ends when it is asked to (`capture::End`, set by `Control`), not when `Capture::stop` runs: opening or closing a
device or saving a checkpoint can take seconds, and `duration_s`/`ended` are anchored to that `End` timestamp. The queue is bounded (`BACKLOG`): if the
disk hangs, audio is dropped and counted in `Health::callback_errors` instead of filling the memory. The channels stay in step by host time.
On macOS 26 a tap can reportedly turn to zeros for good after some minutes while its callbacks go on
([Apple forum 825780](https://developer.apple.com/forums/thread/825780); not seen here), and only a new tap and aggregate device help. Nothing tells
that from an app that is silent, so the keeper replaces the tap after 10 s of zeros while an app plays, then after 20, 40 and every 60 s until
there is sound (`SILENT_AFTER`). It doesn't warn: with an idle app that would be a false alarm for the whole meeting. The tap
runs at the output's rate, so it is resampled here with a windowed sinc. Capture refuses to start in a dark wake, when audio hardware is off.
The chunker mixes the two streams and cuts at a quiet stretch (under -50 dBFS or 6 dB over the noise floor) after
3 minutes (`MIN_CHUNK_S`; half of `meeting_chunk_seconds` if shorter, so there is time to find a pause)
or at `meeting_chunk_seconds`, so a chunk stays under the 25 MB multipart cap (mono 16 kHz
FLAC). Layout: `DATA_DIR/meetings/<id>/{meta.json, chunks/NNNN.flac, transcript.raw.md,
transcript.md, summary.md}`; `meta.json` lists each chunk (status, error, and its diarized
segments once done) and the stored speaker map (`"c1:0": "Speaker 1"`). A chunk is entered
in meta as `pending` before its part is written. `meetings finalize N` re-transcribes only
chunks that are not `done`, from their part on disk (a missing or unreadable part stays
`failed` with the reason), then merges speakers, rewrites `transcript.md` and the summary;
`summarize N` redoes only the summary. The chunk still being recorded is saved every 20 s as `open`
(`Pipeline::checkpoint`), which `finalize` treats like any unfinished chunk, so a crash loses seconds.
SIGTERM and SIGHUP stop the recording and finish the meeting (after SIGHUP the std streams go to
/dev/null: printing to a closed terminal raises). `store::acquire(meeting)` locks `<id>/.lock` for whoever
records or changes a meeting, `store::busy` probes it.
After rendering, `meeting/cleanup.rs` sends the turns (`cleanup_model`, `cleanup_instructions`) in numbered
batches of ~6000 characters and puts the answers back under the original headers, so the model never
handles headers or gap notes. Turns it dropped (and their neighbours), changed too much in length, or
translated (letter-trigram overlap under 0.2) are kept as transcribed; a batch without its last turn is
rejected whole, since the model may have renumbered. `cleanup_status` is `ok`, `partial: …` or `failed: …`
(no turn cleaned); `cost_cleanup` counts rejected answers too. The summary model's `# title` line goes to
`title` in meta if that is empty, never into `summary.md`. The summary reads the cleaned text when cleanup worked. `transcript.raw.md` is never
cleaned. `meetings clean N` re-renders from meta and redoes only cleanup; `meetings help [ACTION]`
prints the help texts in `meeting/cli.rs` (no API key). Read-only CLI queries wrap
`meeting/query.rs`: `meetings list --since WHEN` (7d/24h/30m or YYYY-MM-DD; row numbers stay those of
the full list), `meetings show N|latest [--from TIME] [--to TIME] [--speaker NAME]` (turns from
`transcript.md`, uncapped) and `meetings search WORDS [--since] [--limit]`; `store::resolve` accepts
`latest` everywhere. After a recording `meetings start` releases its locks, asks for a name on a TTY
(default `query::display_name`, typed text saved as `title`) and prints the list number. A failed speaker merge prints a line and keeps
`Speaker cN-M` labels.
Speakers across chunks: each chunk's numbers are its own, so `voices::match_voices` holds "roll calls": up to 8 s of every
(chunk, local speaker) in one recording (at most ~10 min of clips), diarized by `meeting_model`; the same number means the same
voice. Three, in different orders, vote; clustering never merges two speakers of one chunk who both spoke 5 s, nor
mic with call. One roll call alone confused similar voices in 6 of 26 synthetic meetings; with this, 99.3% of
words got the right speaker (worst 95.1%), and 99.7% in an hour of 14 chunks. The LLM merge by text (`speakers::reconcile`) got
98.3% (worst 83%) on those content-rich scripts but 50-85% on a real casual chat, voices 99.1% (Dec 2026); it is only the fallback
when every roll call fails, and says so. `meetings finalize N` redoes the matching for older meetings.
"You": the chunker keeps each channel's loudness (10 values/s, int8 dB) next to the audio
(`chunks/NNNN.levels.npy`), and `channels::attribute` names each diarized speaker's side: `mic`, `call` or
`unsure` (`sides` in meta), splitting one the diarizer mixed from both. Someone on the call is always
audible in the system audio, whatever leaks into the mic. Both ways of matching speakers use the sides and
never merge a mic speaker with one on the call. Nobody is labelled "You" or guessed to be the user
(both removed Dec 2026 at the user's request: a wrong label is worse than none); the user says so in the naming screen, with `meetings you`, or when
`meetings start` asks. `you` in meta holds the `Speaker N` labels shown as "You" (None: unknown, []: the
user said none); `speakers` keeps the numbers, so it can be undone.
`names` in meta (`{"Speaker 2": "Anna"}`) works the same way, given in the dashboard (`tui/speakers.rs`); `labels::assign` swaps
only the headers of `transcript.md`, and `labels::carry_over` moves names and `you` along when `finalize` renumbers. With real
voices (two short in-room recordings spliced with TTS callers, 12 variants, Dec 2026), at most 4 of ~430 words per
meeting were put on the wrong side of the call. Not measured on real calls.
Key terms go to the diarizing endpoint as one form field each: a JSON list counts as one term, limited to 100 characters.
Dictation settings that apply: `device` (`meetings start -d`), `language`, key terms (STT, cleanup and summary; after a
400 the pipeline stops sending them to STT and says so once), `cleanup_model` (unless `meeting_cleanup_model` is set)/`_instructions`/`_reasoning`/
`_routing`. `meeting_cleanup` replaces the `cleanup` switch. The cleanup guide is left out on purpose: its
examples keep spoken Finnish, meetings are turned into standard written language.
All requests follow `data_policy` (default `zdr`); `meeting_model` must have an
endpoint that diarizes under it (`meeting_model_problem`), checked after acquiring `meeting.lock` and before recording.

**Meetings: known gaps and future tests** (Dec 29 2026; nothing here is built).
- *Alignment with a Bluetooth mic* is not measured. The built-in mic heard the loudspeakers 20 ms after the tap (`capture` example,
  Dec 29 2026, macOS 26.7.3); `channels.rs` tolerates the mic being about 0.2 s early or 0.4 s late.
- *Not tried*: unplugging devices during a real meeting, sleep during one, a Mac without a built-in output, macOS 15.
- *Asking for the permission*: Chromium finds out by writing a tap's description back (`tap::probe`, which creates a tap without an aggregate device and gets `!hog` when denied; the `capture` example prints the outcome). `permissions::granted(ScreenRecording)` checks `CGPreflightScreenCaptureAccess()` first and falls back to `tap::probe().is_ok()` so apps granted "System Audio Recording Only" work too. Still verify `tap::probe` with Screen Recording only and with System Audio Recording Only.
- *System audio permission only*: macOS has a lighter one than Screen Recording ("System Audio Recording Only"), but only apps with
  `NSAudioCaptureUsageDescription` can ask for it, and only private API says whether it is granted.
- *Boosting faint speech, for in-person meetings.* People far from the mic come in at about -55 to -65 dBFS (someone close:
  -20 to -35) and are transcribed and diarized badly. One trial on one 5.6 min Finnish recording, a slow gain
  towards -26 dBFS of at most +30 dB on everything quiet: 30 -> 39 turns, 5 -> 4 speakers, several garbled words became right ("Ovenaste
  alkoholi juoma" -> "Omenasta tehty alkoholijuoma"), some mistakes stayed. The same audio in one piece without gain was
  no better than in chunks, so chunking wasn't the cause. To build: gain on the mic only, before the mix; only on likely
  speech clearly over the noise floor; capped and smoothed; clear speech untouched; the original audio kept. Not while
  the call side is active: it would lift leaked call audio. Before turning it on by default, compare WER, speaker count and invented words
  in noise-only stretches over several in-person recordings.

**Meetings in the dashboard.** The TUI never uses `capture` or `meeting::cli`: `MeetingSession` (`meeting/session.rs`)
starts `whisperer meetings start --events` (this same program) in its own session and reads JSON lines (`started`,
`level` ~10/s, `status` with concise bar warnings, `message` with `MessageLevel`, `finishing`, `finished` with `ok`, `cancelled`, `discarded`; `SessionEvent`), then adds
`exited`. A separate process so that a meeting survives whatever happens to the dashboard. stdin is the
lifeline: `stop` ends the recording, `discard` also deletes it (`Pipeline::abandon` first, so that a late answer can't
write the folder again; event `discarded`), end of file is like `stop` (front end quit, crashed or killed; checked with
`kill -9`), after which the child writes nothing more and finishes the meeting. stderr is read on a separate pipe into structured warning/error events (and `hide_caught_panics` suppresses caught-panic stderr noise from `guarded` in `--events` mode) so nothing prints over the TUI or corrupts the JSON stream. The recording bar has a state of its own, so dictation keeps working and showing its state; changing the mic or relevant settings during an active meeting notes that the active meeting keeps its own. Stopping (or cancelling while starting), discarding
and quitting while recording take a second press within `CONFIRM_S`; deleting a saved meeting asks in a box and takes `y`. The list and details are modal so that
dashboard keys (`x` deletes) don't reach the dictation history. `MeetingDetails` also runs `r` (Re-summarize) and `shift+f` (Finalize) in the background (`System::finalize`, tracked per meeting in `Cx::meeting_jobs`), and `MeetingSettingsScreen` picks `meeting_model` alongside cleanup and summary models. In events mode nothing is asked: the name is
the summary model's, and an open "which speaker is you" becomes a hint to name speakers (`h, enter, s`).

**Meetings MCP.** `whisperer mcp` (`meeting/mcp.rs`) is read-only and uses
`meeting/query.rs`. Never call `capture` or `meeting::cli`. Write only newline-delimited
JSON-RPC to stdout. Map wrong argument types to `-32602` and `QueryError` to `isError`.

- `list_meetings` defaults to 20 results with `has_more`. `search_transcripts` ranks by
  hit density, weights titles and summaries double, and gives inflected forms half
  weight. Finnish consonant gradation is heuristic, so related words can match.
- `list_meetings` and `get_meeting_notes` report `state` (recording, processing, done
  or incomplete) and `updated` (newer transcript or summary mtime in UTC, null if neither
  exists). Notes also report `transcript_available`. If the summary is missing, use
  `get_transcript` when available.
- `whisperer mcp install [claude] [desktop]` registers the absolute executable path
  with argument `mcp`. Use Claude's user scope or atomically merge the Desktop config,
  leaving invalid JSON untouched.

**Plain mode.** `whisperer run --plain` (also used when stdout isn't a TTY); `c` toggles
cleanup for the session without saving.

**Benchmarking.** `whisperer record` records clips to `~/.local/share/whisperer/samples/`
and asks for a reference transcript (drafted by `draft_model`, kept separate from
`model` to avoid bias). Nothing is written until you answer: Enter keeps the draft as
reference, typed text replaces it, `-` saves the audio only, `x` deletes the clip.
`d` at the "Enter to record" prompt switches the microphone for that session
(`-d NAME` / `--choose-device` at launch also work); the config is not changed.
Alternatively use `--save-dir` and rename the corrected `*.draft.txt` to
`*.txt`. `whisperer bench [FILES|DIRS] [-m MODEL ...] [--keyterms-ab] [--workers N]` (default 1
worker) prints transcript, latency (all attempts, backoff excluded), WER and cost. WER ignores case, punctuation and
`[sound-event]` tags but counts word splits. Requests retry on 402/429.
