# whisperer

Dictation for macOS that types wherever your cursor is. Press a hotkey, talk, press it
again, and the text appears in the focused text field: an editor, a chat box, a
terminal, anything.

Speech goes to a speech-to-text model on [OpenRouter](https://openrouter.ai), so you
can pick any of them and pay per use (the default costs about ten cents per hour of
audio). An optional cleanup step removes the "umm"s and applies corrections like
"Tuesday, no wait, Wednesday" before the text is inserted.

You need a Mac and an [OpenRouter API key](https://openrouter.ai/keys).

## Install

```bash
curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/scripts/install.sh | sh
```

Then open a new terminal window and run `whisperer`. The first launch asks for your
API key (stored in the macOS Keychain), lets you pick a microphone, and points you to
any macOS permissions that are missing.

The script downloads one program from the newest GitHub release, checks its checksum and puts
it in `~/.local/bin`. Nothing else is required.

**Private repo access?** While the repository is private, the line above returns 404. If you've
been given access and have an SSH key on GitHub, use:

```bash
git clone --depth 1 git@github.com:silverbaum/whisperer.git /tmp/whisperer && sh /tmp/whisperer/scripts/install.sh
```

Or with the [GitHub CLI](https://cli.github.com), logged in:

```bash
gh api repos/silverbaum/whisperer/contents/scripts/install.sh -H "Accept: application/vnd.github.raw" | sh
```

**Using a coding agent?** Ask it to "install whisperer from
https://github.com/silverbaum/whisperer". [AGENTS.md](AGENTS.md) tells it the steps
and what you have to do yourself.

Update with `whisperer update` or Settings → Version: it installs the newest release from
GitHub, which whisperer uses from its next start. macOS may ask again whether whisperer may read
its API key from the Keychain; choose Always Allow. If an update fails, the version you have stays.
To uninstall: `whisperer key delete`, then `rm ~/.local/bin/whisperer`.

**Coming from 0.9 or older (Python)?** `whisperer update` works for this step too and needs nothing
new. Your settings, history, meetings and API key stay. As before, uv has the program then:
uninstall it with `uv tool uninstall whisperer`.

## Permissions

macOS asks for three permissions, and they're granted to your terminal app (Terminal,
iTerm, Ghostty…) rather than to whisperer:

- **Microphone**, to record
- **Input Monitoring**, for the global hotkey (you may need to restart the terminal)
- **Accessibility**, to paste into other apps. Without it, the text is left on the
  clipboard for ⌘V.

Recording meetings (`whisperer meetings start`) also needs **Screen & System Audio Recording**
for your terminal app. Dictation never asks for it, and `whisperer meetings start` opens the
pane if it's missing.

whisperer only brings these up while something is missing, and `p` opens the right
System Settings page.

## Using it

The default hotkey is **ctrl+option+space**. Press it to start, press again to stop.
The dashboard shows the recording, your recent dictations and what each one cost.
The keys are listed on screen; the main ones:

| Key | |
|---|---|
| `m` | change the transcription model |
| `c` / `C` | cleanup on or off / cleanup model |
| `k` | key terms: names and jargon to spell exactly |
| `d` | microphone |
| `M` (shift+m) | record a meeting; twice to stop (macOS 15+, see [Meetings](#more)) |
| `X` (shift+x) | twice: discard the meeting being recorded; nothing is kept |
| `h` | meetings: list, details and summary; in the details `s` names the speakers, `o` / `t` opens the summary / transcript, `f` shows it in Finder; `x` deletes a meeting after asking |
| `s` | settings: language, hotkey, hold-to-talk, cleanup instructions, recording limit, meetings… |
| `/` | filter history |
| `v` / `enter` | show (with `c` to re-clean) / copy the selected dictation |
| `R` | retry the last failed recording |
| `esc` | discard the recording, or the result of the transcription in progress |

**Key terms** make a big difference for names. In a test with made-up names, every
model that supports them got them all right with key terms and missed some without. They're saved in
`~/.config/whisperer/keyterms.txt` if you'd rather edit the file. Whisper and Parakeet
don't accept them: whisperer warns you, and the switch on the key terms screen turns
them off.

**Cleanup** is off by default, and with the default transcription model you
usually won't need it. It's worth turning on with a cheaper, less accurate model like
Whisper. It rewrites the dictation into what you'd have typed: fillers, false starts
and rambling go, spoken corrections ("Tuesday, no wait, Wednesday") are applied, and
the meaning stays. The default, `openai/gpt-6-luna`, adds under a second and costs
well under a cent per hundred dictations. Settings → Cleanup guide lets you edit the
examples it follows.

## Models

The model pickers start with a shortlist with prices and notes from a small
Finnish/English test (one speaker, so treat it as a rough guide), and you can type to
search everything OpenRouter offers.

- `microsoft/mai-transcribe-2.5`, the default: fast, $0.10 per hour, accurate enough
  that cleanup is usually unnecessary; masks profanity
- `elevenlabs/scribe-v2`: the most accurate, about twice the price; a good backup when
  Microsoft's endpoint doesn't answer; keeps profanity
- `nvidia/parakeet-tdt-0.6b-v3`: $0.06 per hour; English almost as good as Scribe,
  other languages much weaker, so turn cleanup on; ignores key terms
- `openai/whisper-large-v3-turbo`: $0.01 per hour, the cheapest usable one. It needs
  cleanup, ignores key terms, and can translate when you mix languages in one clip

MAI 2.5's price is promotional; if it goes up, Parakeet with cleanup is the cheap
alternative and Scribe the accurate one.

`whisperer models` lists them in the terminal.

## More

- `whisperer --help` lists every command: config, history, microphone, benchmarking.
- Settings live in `~/.config/whisperer/config.toml` (`whisperer config edit`).
- History is in `~/.local/share/whisperer/history.jsonl`, readable only by you.
  `whisperer history --stats` shows where the time goes (transcription, cleanup, paste).
- Pasting goes through the clipboard, and what was there comes back a moment later:
  text, rich text, HTML, links, files and images. App-specific formats aren't kept,
  so cells copied in Excel come back as text and HTML, without formulas. Keeping them
  would make each paste wait while that app creates them. `whisperer config set insert type`
  types the text instead and leaves the clipboard alone.
- Recordings are uploaded as FLAC: lossless and about half the size of WAV. If a model
  refuses it, whisperer resends WAV; `whisperer config set audio_format wav` always sends WAV.
- By default, whisperer requests OpenRouter's zero data retention (ZDR) routing.
  Self-serve accounts allow Safety Retention endpoints by default: these can keep audio
  and text from any request to prevent abuse. To exclude them, choose **ZDR only** in
  [OpenRouter's privacy settings](https://openrouter.ai/settings/privacy).
  If a model has no eligible provider, pick another or choose "no data collection" in
  Settings → Data policy, which permits temporary retention. Use `--data-policy deny`
  to do that for one command. `any` lifts whisperer's restriction; OpenRouter account
  settings and guardrails still apply.
- `whisperer run --plain` prints a simple log instead of the dashboard.
- Meetings (macOS 15 or newer): `M` in the dashboard or `whisperer meetings start [--title TEXT]` records your microphone
  and the system audio (whatever the Mac plays, so the other people on a call) until you
  press Ctrl-C (`M` twice in the dashboard, which shows the level and the latest transcript; you can keep dictating, and
  quitting finishes the meeting in the background). Audio is transcribed with speaker labels in chunks while you record; when
  you stop, whisperer matches the voices across the chunks into `Speaker 1…N` (anonymous, no names), writes
  `transcript.md`, has your `meeting_cleanup_model` tidy it (fillers, self-corrections, punctuation, misheard words;
  speaker lines stay as they are), and asks a chat model for `summary.md` with a summary and action items.
  The summary model also gives the meeting a title, unless you did with `--title`. At the end whisperer
  asks for a name (Enter keeps that title) and prints the meeting's number in the list. Closing the terminal
  stops the recording and finishes the meeting in the background; after a crash, `meetings finalize N`
  recovers all but the last seconds.
  `transcript.md` is the cleaned text; `transcript.raw.md` stays as the untouched record, and any turn the
  model drops, translates or changes too much in length stays as transcribed.
  Speakers are numbered; whisperer doesn't label you by itself. `meetings start` asks which speaker is you
  when it finishes (Enter skips), and `meetings you N` sets or removes the `You` label later.
  To name speakers, open the meeting in the dashboard (`h`, `enter`) and press `s`: each voice is shown with things it
  said, a name field and a Me box. The names go into the transcript at once;
  "Save + rewrite summary" also has the summary written again with them (one paid request).
  Meetings use the microphone, `language`, key terms and `cleanup_*` model settings you chose for dictation
  (`meetings start -d NAME` for another microphone), but not the cleanup guide or the `cleanup` switch.
  Everything is sent according to your `data_policy` (ZDR by default). Under `zdr`,
  `whisperer meetings start` checks before recording that the transcription model has a ZDR
  endpoint that diarizes, and refuses to start if not; a summary model without a ZDR
  endpoint only prints a warning (the transcript is kept and `meetings summarize N`
  retries). Under `deny` and `any` nothing is checked up front: a model that can't
  diarize fails on the first chunk.

  Each meeting is a folder in `~/.local/share/whisperer/meetings/<id>/` with `meta.json`,
  `transcript.md`, `transcript.raw.md` (per-chunk speaker labels, as transcribed), `summary.md` and the audio as FLAC parts in `chunks/`. The audio stays
  so a failed chunk can be retried:

  | Command | |
  |---|---|
  | `whisperer meetings` | list meetings: number, date, length, cost, title or first summary line, and what is unfinished with the command to fix it (same as `whisperer meetings list`) |
  | `whisperer meetings list --since 7d` | only meetings started since 7d / 24h / 30m or YYYY-MM-DD (numbers stay as in the full list) |
  | `whisperer meetings start [--title TEXT]` | record microphone + system audio until Ctrl-C, then write the transcript and summary |
  | `whisperer meetings show N \| latest [--from 10:30] [--to 11:00] [--speaker NAME]` | print transcript turns, optionally from/to a point in the call |
  | `whisperer meetings search WORDS [--since WHEN] [--limit N]` | search transcripts and summaries across meetings |
  | `whisperer meetings summary N` | print the summary |
  | `whisperer meetings transcript N` | print the transcript |
  | `whisperer meetings clean N` | redo the LLM cleanup of the transcript from the stored chunks (no re-transcription, no new summary) |
  | `whisperer meetings summarize N` | write the summary again from the existing transcript |
  | `whisperer meetings finalize N` | re-transcribe chunks that failed or never finished (finished ones aren't re-sent), then redo transcript, cleanup and summary |
  | `whisperer meetings you N [SPEAKER]` | say which speaker is you (`you 1 2`), or `none`; without SPEAKER, show each one with a quote |
  | `whisperer meetings delete N` | delete the meeting folder, audio included; asks first (`--yes` doesn't) |
  | `whisperer meetings help [ACTION]` | explain what each action does and costs |

  Meeting settings (`s` → Meetings in the dashboard has the cleanup and summary ones; or
  `whisperer config set KEY VALUE`):

  | Key | Default | |
  |---|---|---|
  | `meeting_model` | `microsoft/mai-transcribe-2.5` | transcription model for meetings; must support speaker labels |
  | `meeting_summary_model` | `anthropic/claude-sonnet-5.6` | model that writes the summary and action items |
  | `meeting_summary_instructions` | unset | extra rules for the summary, e.g. "list decisions first" |
  | `meeting_cleanup` | `true` | tidy the transcript; separate from `cleanup`, which is for dictation |
  | `meeting_cleanup_model` | unset | model that tidies it; unset = the same as dictation (`cleanup_model`) |
  | `meeting_chunk_seconds` | `600` | longest audio chunk, 60–900; chunks are cut at a pause after 3 minutes, or after half of this if that is shorter |

  **FaceTime calls:** only your side is recorded. macOS doesn't pass FaceTime's call audio to whisperer, and iPhone
  calls answered on the Mac are probably affected too. Before an important call in any app, record a short test.

  Meetings also need Screen & System Audio Recording permission. Dictation never asks for it.
- Meetings MCP: `whisperer mcp` runs a read-only [MCP](https://modelcontextprotocol.io) server on stdio, so an
  agent can read your recorded meetings (transcripts, summaries, action items). It reads the meeting
  folders only: no network, no API key, no writes, and it works while a meeting is recording. Easiest:
  `whisperer mcp install` registers it with Claude Code (user scope), `whisperer mcp install desktop` with
  Claude Desktop (restart it afterwards), or both: `whisperer mcp install claude desktop`. Or by hand:

  - Claude Code: `claude mcp add --scope user whisperer -- whisperer mcp` (`--scope user` makes it
    available in every project, e.g. to a scheduled agent)
  - Claude Desktop, in `~/Library/Application Support/Claude/claude_desktop_config.json`, with the
    absolute path from `which whisperer` (apps started from the Dock don't see `~/.local/bin`):
    `{"mcpServers": {"whisperer": {"command": "/Users/you/.local/bin/whisperer", "args": ["mcp"]}}}`
  - Codex CLI, in `~/.codex/config.toml`:
    ```toml
    [mcp_servers.whisperer]
    command = "whisperer"
    args = ["mcp"]
    ```

  | Tool | |
  |---|---|
  | `list_meetings` | meetings, newest first, at most `limit` (default 20, 0 = all) with `has_more`; filter by `date_from`/`date_to` (YYYY-MM-DD); `updated` is the latest change to the transcript or summary (finalize, summarize, clean) |
  | `search_transcripts` | ranked, fuzzy search across titles, transcripts and summaries (exact words, prefixes of 4+ letters, one-letter typos in 5+ letter words, inflected forms such as budjetti/budjetin at half weight; denser matches rank higher), with short snippets and offsets |
  | `get_transcript` | turns with mm:ss offsets, by time range (`start_s`, `end_s`) or `speaker`; long output is truncated with a `next_start_s` to continue from |
  | `get_meeting_notes` | the stored title, summary and action items; `summary` is null when there is no usable summary, and `transcript_available` says whether `get_transcript` can be read instead |

  whisperer keeps no state for the agent: anything it wants to remember between sessions (which meetings
  it has seen, action items it tracks) it stores itself. Text an agent reads through these tools is sent to
  that agent's model provider, so it leaves whisperer's `data_policy`.
- Developing: `cargo run`, `cargo test`. See [AGENTS.md](AGENTS.md).
