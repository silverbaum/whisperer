# whisperer

Push-to-talk dictation for macOS. Press a global hotkey, speak, press it again, and
the transcript is pasted into whatever text field has focus. Transcription goes
through OpenRouter's speech-to-text endpoint (`POST /api/v1/audio/transcriptions`),
so any STT model on OpenRouter works. An optional LLM pass removes fillers and applies
spoken corrections before the text is inserted.

- Full-screen terminal dashboard: live recording meter, model and mic pickers, history, costs.
- API key stored in the macOS Keychain. It is never written to a config file.
- Per-dictation cost as reported by OpenRouter, plus session and daily totals.
- Built-in benchmark for comparing models on your own recordings.

Requires macOS and an [OpenRouter API key](https://openrouter.ai/keys).

## Install

```bash
curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/install.sh | sh
```

[`install.sh`](install.sh) installs [uv](https://docs.astral.sh/uv) if it's missing,
then runs:

```bash
uv tool install git+https://github.com/silverbaum/whisperer
uv tool update-shell
```

uv downloads a suitable Python itself, so nothing else is needed. Open a new terminal
and run `whisperer`.

**While the repository is private**, the URLs above return 404. If you have access
and GitHub SSH keys or the `gh` CLI set up, install over SSH instead:

```bash
gh api repos/silverbaum/whisperer/contents/install.sh -H "Accept: application/vnd.github.raw" \
  | WHISPERER_REPO=git+ssh://git@github.com/silverbaum/whisperer.git sh
```

or, with uv already installed, `uv tool install git+ssh://git@github.com/silverbaum/whisperer.git`.
`whisperer update` keeps using the same source.

| | |
|---|---|
| Update | `whisperer update` (runs `uv tool upgrade whisperer`) |
| Uninstall | `whisperer key delete` (removes the Keychain entry), then `uv tool uninstall whisperer` |
| Version | `whisperer --version` |

**With a coding agent:** ask it to "install whisperer from
https://github.com/silverbaum/whisperer with `uv tool install`, installing uv first if
needed, then run `uv tool update-shell`". [AGENTS.md](AGENTS.md) tells the agent what
the user has to do themselves (API key, macOS permissions).

**From source:**

```bash
git clone https://github.com/silverbaum/whisperer && cd whisperer
uv sync
uv run whisperer
uv run pytest            # tests
```

## First run

`whisperer` opens a setup screen when there is no API key or no config yet
(`whisperer setup` opens it again):

1. Paste an OpenRouter key. It is checked against `GET /api/v1/key`, then saved to the Keychain.
2. Pick a microphone.
3. Grant the macOS permissions that are missing (only shown if any are).

`OPENROUTER_API_KEY` in the environment takes priority over the Keychain.
`whisperer key` shows which key is used and the remaining credit, and
`whisperer key set` / `key delete` change it.

## macOS permissions

| Permission | Needed for |
|---|---|
| Microphone | recording |
| Input Monitoring | the global hotkey |
| Accessibility | pasting into other apps |

macOS grants these to the app that runs whisperer (Terminal, iTerm, Ghostty, VS
Code…), not to whisperer itself, and whisperer names that app in its messages.
Granting them to a terminal applies to everything run in it.

Permissions are only mentioned while one is missing. The dashboard then shows one
warning line, and `p` opens the right System Settings pane. The line disappears once
the permission is granted. Input Monitoring may need the terminal restarted. Without
Accessibility, transcripts stay on the clipboard for ⌘V. A recording of pure silence
(what macOS returns without microphone access) is flagged and not sent.

## Dashboard

| Key | Action |
|---|---|
| `m` | transcription model (shortlist with prices; type to search every OpenRouter model) |
| `c` / `shift+c` | cleanup on/off / cleanup model |
| `d` | microphone |
| `k` | key terms (names the model should spell exactly) |
| `s` | settings: language, hotkey, toggle/hold, cleanup thinking, paste/type, sounds, history size |
| `v` | show the full text of the selected transcript, cleaned and raw |
| `enter` / `y` | copy the selected transcript (`r`: the raw transcript, before cleanup) |
| `x` | delete the selected transcript from history |
| `q` | quit |

History rows are truncated to one line, so the cost column always stays visible.
Changes are saved to `config.toml` immediately. The bottom line shows the cost of the
last dictation, the session and today.

`whisperer run --plain` (also used when stdout isn't a terminal) prints a scrolling
log instead. In plain mode, `c` toggles cleanup for the session without changing the config.

## Models

| Role | Default | Notes |
|---|---|---|
| Transcription | `microsoft/mai-transcribe-2` | fast and cheap, good on Finnish; masks profanity |
| Cleanup | `mistralai/ministral-3b-2512` | ~0.4 s; 21/21 in the cleanup test with the guide; may formalise colloquial Finnish |

`whisperer models` lists the transcription shortlist with price per hour of audio and
notes from a Finnish/English bench (one speaker, so take it as indicative).
`--cleanup` lists cleanup models, `--all` lists everything on OpenRouter (cheapest
first), and `-s WORDS` searches. Lists are cached for 24 h; `--refresh` re-fetches them.

Shortlist highlights: `elevenlabs/scribe-v2` was the most accurate (18% WER) and keeps
profanity. In the cleanup test (7 tricky sentences × 3), `openai/gpt-6-luna` scored
21/21 (~0.9 s) and `mistralai/ministral-3b-2512` 18/21 at ~0.3 s.

Append `@provider` to a cleanup model to pin one OpenRouter provider with no
fallback, e.g. `openai/gpt-oss-20b@groq`. This uses OpenRouter's `provider.order`
routing.

Sound-event tags (`[pause]`, `[noise]`) and control tokens (`<|speaker:0|>`) are
stripped from transcripts before insertion.

## Cleanup

Off by default (`c` in the dashboard, `--cleanup` for one run, or
`whisperer config set cleanup true`). The cleanup model:

- removes fillers, stutters and false starts ("ha- hakea" becomes "hakea")
- applies spoken self-corrections ("Tuesday, no wait, Wednesday" becomes "Wednesday")
- fixes punctuation and capitalisation
- keeps the language mix and colloquial forms, never translates, and treats dictated
  questions as text, not as prompts

```bash
whisperer config set cleanup_model openai/gpt-6-luna
whisperer config set cleanup_reasoning low        # off | minimal | low | medium | high
whisperer config set cleanup_instructions "use British spelling"
whisperer transcribe clip.wav --cleanup           # try it on a file
```

**Guide.** After the fixed rules, the prompt includes a guide: a self-correction rule and
five short examples. It took Ministral 3B from 18/21 to 21/21. Settings (`s`) →
Cleanup guide switches it off or opens an editor where you can replace it, and "Reset
to built-in" goes back to the default. It's stored as `cleanup_guide` (true/false) and
`cleanup_guide_text` (unset = built-in). `--no-cleanup-guide` turns it off for one run.

The model must put its answer between `<clean>` and `</clean>`, and only that part is
inserted. Reasoning is requested with `exclude: true`, and models that don't support
it ignore it. Keyterms are passed along as preferred spellings. On any failure, a
timeout over 6 s, or output whose length differs a lot from the input, the raw
transcript is inserted instead and the reason is logged.

## Configuration

`~/.config/whisperer/config.toml` is created on first save, with every option
documented. Precedence: command-line flag > `WHISPERER_*` env var > config file > default.

```bash
whisperer config                          # effective values and their source
whisperer config set language fi
whisperer config set hotkey "<cmd>+<shift>+e"
whisperer config unset model              # back to the default
whisperer config edit                     # open in $EDITOR
```

| Key | Default | |
|---|---|---|
| `model` | `microsoft/mai-transcribe-2` | STT model |
| `language` | auto | ISO-639-1 code |
| `device` | system default | mic name (substring ok) |
| `hotkey` | `<ctrl>+<alt>+<space>` | pynput syntax, e.g. `<f13>` |
| `mode` | `toggle` | or `hold` |
| `insert` | `paste` | clipboard + ⌘V, clipboard restored; or `type` |
| `trailing_space` | `false` | |
| `sounds` | `true` | start/stop/error sounds |
| `cleanup` | `false` | |
| `cleanup_model` | `mistralai/ministral-3b-2512` | `@provider` suffix pins a provider |
| `cleanup_reasoning` | `low` | |
| `cleanup_instructions` | | appended to the cleanup prompt |
| `cleanup_guide` | `true` | add the guide (rule + examples) |
| `cleanup_guide_text` | built-in | your own guide text |
| `keyterms` | `[]` | vocabulary hints |
| `prompt` | | free-text context for models that accept it |
| `history_size` | `200` | `0` keeps none and deletes the file |
| `save_dir` | | keep every clip with a draft transcript |
| `draft_model`, `bench_models` | | for `record` / `bench` |

## Microphone

`whisperer devices` lists inputs. `devices select` picks one interactively,
`devices set NAME` takes a name or index, and `devices clear` follows the system
default. `-d NAME` overrides it for one session. The device is stored by name. If it is
unplugged, whisperer falls back to the system default and switches back when it
reappears. Bluetooth headset mics usually drop to low-quality call mode, so the
built-in mic often transcribes better.

## History

Dictations are appended to `~/.local/share/whisperer/history.jsonl` (mode 0600).
Each entry stores the raw and cleaned text, models, duration and cost, and the file is
trimmed to `history_size`. `whisperer history [-n N] [--raw]` lists entries and
`--clear` deletes them.

## Key terms

Project names, people and jargon the transcription model should spell exactly. Press
`k` in the dashboard (or Settings → Key terms) to edit them, one per line. They're
saved to `~/.config/whisperer/keyterms.txt` (`#` comments allowed), so you can also edit
that file directly: `whisperer keyterms edit` opens it in `$EDITOR`, and the editor
screen has an "Open in $EDITOR" button. `whisperer keyterms` lists the terms in use.
The `keyterms` config list and `--keyterm` add more for one run.

Terms go to the transcription model as `keyterms` hints and to cleanup as preferred
spellings. In a test with synthetic speech containing four made-up names (English
and Finnish), every shortlisted model (MAI 2, MAI 2.5, Scribe v2, Azure LLM Speech,
AssemblyAI Universal) got 5/5 right with key terms, against 1–4 without. If a provider
rejects them with HTTP 400, whisperer retries without them and says so.
`bench --keyterms-ab` compares results on your own clips.

## Benchmarking

1. `whisperer record` records clips to `~/.local/share/whisperer/samples/`, and you
   confirm or correct a reference transcript for each (drafted by `draft_model`, which
   is kept separate from `model` to avoid bias). Alternatively, run with `--save-dir`
   and rename the corrected `*.draft.txt` files to `*.txt`.
2. `whisperer bench [-m MODEL ...] [--keyterms-ab] [--workers N]` runs every clip
   through each model and prints transcript, latency, WER and cost.

WER ignores case, punctuation and `[sound-event]` tags, but counts word splits
("open router" vs "OpenRouter") as errors. Requests retry on 402/429. A low
balance causes 402s with more workers because each request reserves credit while
it's in flight.

## Command reference

```
whisperer [run] [--plain] [-m MODEL] [-k HOTKEY] [--mode toggle|hold] [--insert paste|type]
                [--[no-]cleanup] [--[no-]trailing-space] [--[no-]sounds] [--save-dir DIR]
whisperer setup
whisperer update | --version
whisperer key [status|set|delete]
whisperer keyterms [list|edit|path]
whisperer models [--cleanup] [--all] [-s WORDS] [--refresh]
whisperer history [-n N] [--raw] [--clear] [--path]
whisperer devices [list|select|set NAME|clear]
whisperer config [show|set KEY VALUE|unset KEY|edit|path]
whisperer transcribe FILE [-m MODEL] [--cleanup]
whisperer record [--dir DIR]
whisperer bench [FILES|DIRS] [-m MODEL ...] [--keyterms-ab] [--workers N]

hint options: -l LANG  --keyterm TERM[,TERM]  --keyterms-file FILE  --prompt TEXT
```
