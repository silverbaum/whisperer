# whisperer

Local push-to-talk transcription. Press a global hotkey, speak, press again — the
transcript is pasted into whatever text field has focus. Transcription goes through
OpenRouter's speech-to-text endpoint (`POST /api/v1/audio/transcriptions`), so any
STT model there works.

Default model: `microsoft/mai-transcribe-2` (fast, cheap, strong on Finnish in our
bench). Alternatives: `microsoft/azure-llm-speech` (slightly more accurate),
`elevenlabs/scribe-v2` (doesn't mask profanity, which Azure and MAI do).

Sound-event tags some models emit (`[pause]`, `[noise]`) and control tokens
(`<|speaker:0|>`) are stripped before pasting.

## Setup

```bash
uv sync
uv run whisperer
```

The first run walks you through setup: paste an OpenRouter API key (from
https://openrouter.ai/keys; it's checked and stored in the macOS Keychain), pick a
microphone, and grant any macOS permissions that are missing. Run `whisperer setup`
to go through it again.

`whisperer key` shows which key is in use and how much credit is left;
`whisperer key set` / `key delete` change it. An `OPENROUTER_API_KEY` environment
variable, if set, takes priority over the Keychain.

Or install it as a tool: `uv tool install --editable .` then run `whisperer`.

### macOS permissions

whisperer needs **Microphone** (recording), **Input Monitoring** (the hotkey) and
**Accessibility** (pasting). macOS grants these to the app that runs whisperer
(Terminal, iTerm, Ghostty, VS Code…), not to whisperer itself, so it names that app.

You only hear about permissions when one is missing: a single warning line in the
dashboard (press `p` to open the right System Settings pane), which disappears by
itself once granted. Without Accessibility, transcripts are left on the clipboard
for ⌘V instead of being lost; a recording of pure silence (what macOS returns
without microphone access) is flagged and not sent. Input Monitoring may need the
terminal restarted after granting.

Granting these to a terminal applies to everything run in it, which is worth
knowing before you grant them.

## Usage

```
whisperer [run] [--plain] [-m MODEL] [-k HOTKEY] [--mode toggle|hold] [--insert paste|type]
                [--[no-]trailing-space] [--[no-]sounds] [--save-dir DIR]
whisperer transcribe FILE [-m MODEL]
whisperer record [--dir DIR]                 # record bench clips + reference text
whisperer bench [FILES|DIRS] [-m MODEL ...] [--keyterms-ab] [--workers N]
whisperer models [--cleanup] [--all] [-s WORDS] [--refresh]
whisperer setup                              # guided setup again
whisperer key [status|set|delete]
whisperer history [-n N] [--raw] [--clear] [--path]
whisperer devices [list|select|set NAME|clear]
whisperer config [show|set KEY VALUE|unset KEY|edit|path]

hint options (all commands except models):
  -l LANG  --keyterm TERM[,TERM]  --keyterms-file FILE  --prompt TEXT
```

### Dashboard

`whisperer` opens a full-screen dashboard. It listens for the hotkey in the
background, shows a live recording meter and a spinner while transcribing or
cleaning up, lists this session's dictations with their cost, and lets you change
settings with single keys:

| Key | Does |
|---|---|
| `m` | pick the transcription model (shortlist with prices, type to search all) |
| `c` | turn cleanup on or off |
| `shift+c` | pick the cleanup model |
| `d` | pick the microphone |
| `s` | settings: language, hotkey, hold/toggle, cleanup thinking, paste/type, sounds, transcripts to keep |
| `enter` / `y` | copy the selected transcript (`r` copies it before cleanup) |
| `x` | delete the selected transcript from history |
| `q` | quit |

Changes are saved to `config.toml` straight away. The cost line shows the last
dictation, this session and today (including earlier sessions).

### History

The last 200 dictations are kept in `~/.local/share/whisperer/history.jsonl`
(readable only by your user), with the text before and after cleanup, models and
cost. Change how many with `s` in the dashboard or `whisperer config set
history_size 50`; `0` keeps none and deletes the file. `whisperer history` lists
recent ones, and `whisperer history --clear` deletes them. `whisperer run --plain` (or running
without a terminal) gives the old scrolling log instead.

### Options

- Default hotkey: `<ctrl>+<alt>+<space>` (pynput syntax, e.g. `<cmd>+<shift>+e`, `<f13>`).
- `--mode toggle` (default): press to start, press again to stop. `--mode hold`: record while held.
- In `--plain` mode, press `c` to toggle LLM cleanup for the rest of the session
  (the config isn't changed).
- While recording, the terminal shows a pulsing dot, the elapsed time and a live
  microphone level meter. After each dictation it logs the cost OpenRouter reported
  (transcription plus cleanup) and a running total for the session.
- `--insert paste` (default) puts text on the clipboard, sends Cmd+V and restores the
  previous clipboard. `--insert type` simulates keystrokes instead.

## Configuration

Settings live in `~/.config/whisperer/config.toml`, created with every option
commented out and documented the first time you change something. Precedence:
command-line flag > `WHISPERER_*` environment variable > config file > built-in default.

```bash
whisperer config                          # effective values and where each comes from
whisperer config set model elevenlabs/scribe-v2
whisperer config set language fi
whisperer config set keyterms "OpenRouter, pynput, Unisport"
whisperer config unset model              # back to the default
whisperer config edit                     # open in $EDITOR
```

Keys: `model`, `language`, `device`, `hotkey`, `mode`, `insert`, `trailing_space`,
`sounds`, `save_dir`, `keyterms`, `prompt`, `draft_model`, `cleanup`, `cleanup_model`,
`cleanup_reasoning`, `cleanup_instructions`, `history_size`, `bench_models`. Each also has an env var
(`WHISPERER_MODEL`, …) for one-off overrides. The API key is never written to the
config; it lives in the Keychain or in `OPENROUTER_API_KEY`.

### Choosing models

`whisperer models` lists a shortlist of transcription models with price per hour of
audio and notes from our own Finnish/English bench, marking the one in use.
`--cleanup` does the same for cleanup models, `--all` lists every OpenRouter model
cheapest first, and `-s WORDS` searches. Lists are cached for 24 hours
(`--refresh` to update).

## Microphone

On first launch from a terminal (with more than one input), whisperer asks which
microphone to use and saves it as `device` in `config.toml`.

- `whisperer devices` lists inputs and marks the system default and whisperer's default.
- `whisperer devices select` picks the default interactively. `devices set NAME`
  takes a name (substring ok) or index. `devices clear` follows the system input again.
- `run` and `record` accept `-d NAME` / `WHISPERER_DEVICE` for one session, or
  `--choose-device` to pick at launch (and optionally save it).

The device is stored by name and looked up at each recording. If it's unplugged,
whisperer falls back to the system default, and picks it up again once it's
reconnected. Using a Bluetooth headset's mic usually forces it into low-quality
call mode, so the built-in mic often transcribes better.

## LLM cleanup (optional)

Off by default. When on, a fast chat model tidies each transcript before it's inserted:
it removes fillers and stutters ("ha- hakea" becomes "hakea"), applies spoken corrections
("Tuesday, no wait, Wednesday" becomes "Wednesday") and fixes punctuation. It keeps
your language mix and colloquial forms, never translates, and treats dictated
questions or instructions as text to clean, not as requests.

```bash
whisperer config set cleanup true                 # or --cleanup for one run
whisperer config set cleanup_model google/gemini-4-hydrogen  # default: openai/gpt-6-luna
whisperer config set cleanup_reasoning low        # off, minimal, low, medium, high
whisperer config set cleanup_instructions "use British spelling"
whisperer transcribe clip.wav --cleanup           # try it on a saved clip
```

The default is `openai/gpt-6-luna` with low thinking, which adds about 0.8 s per
dictation and was the most accurate in testing. `google/gemini-4-hydrogen` was
equally accurate but slower (about 2 s); `deepseek/deepseek-v4.1-flash-1017` is
cheapest but sometimes misses spoken corrections. With thinking `off`, models skip some spoken corrections, and some
(Hydrogen) think anyway and run out of room.

The model is told to put its answer between `<clean>` and `</clean>`, and only that
part is inserted, so any thinking or notes outside the tags never reach the text
field. Hidden thinking counts toward the output limit, so it is 4096 tokens plus the
text length when thinking is on. Your keyterms are passed along as preferred
spellings. If the call fails, takes more than 6 s, or the output's length differs
a lot from the input (a sign the model answered or rewrote the text), the raw
transcript is inserted instead and the reason is logged. Clips kept with
`--save-dir` always store the raw transcript, so the bench stays verbatim.

## Keyterms

Names, jargon and project words the model should prefer. Put one per line in
`~/.config/whisperer/keyterms.txt` (`#` comments allowed); it's loaded automatically.
The config `keyterms` list and `--keyterm` add more. `--prompt` sends free-text context for
models that accept it.

Support varies by provider. If a provider rejects them with HTTP 400, whisperer
retries without them and logs it (fish-audio does this). Some providers accept them
but appear to ignore them. Use `bench --keyterms-ab` to see which ones help.

## Benchmarking models

1. `whisperer record`: press Enter to start and stop. Each clip is saved to
   `~/.local/share/whisperer/samples/` and you confirm or correct a reference transcript
   (`clip.wav` gets `clip.txt` beside it). Record what you actually dictate. Drafts
   come from `--draft-model` (default `microsoft/azure-llm-speech`), kept separate from
   the dictation default so accepting a draft doesn't favour the model you use.
   Alternatively, run the daemon with `--save-dir` to keep real clips, then rename
   the corrected `*.draft.txt` files to `*.txt`.
2. `whisperer bench`: runs every clip through the `bench_models` from your config
   (`whisperer config set bench_models "a/model, b/model"`; `whisperer models --all`
   lists every OpenRouter STT model) and prints each
   transcript, latency, word error rate (WER) against the reference, and cost
   reported by OpenRouter. Add `--keyterms-ab` to run each model with and without
   keyterms. Choose models with repeated `-m`.

WER ignores case, punctuation and `[sound-event]` tags but counts word splits ("open router" vs
"OpenRouter") as errors. Requests run 2 at a time and retry on 402/429. If the
OpenRouter balance is low, more parallel requests fail with 402 because each one
reserves credit while it's in flight.
