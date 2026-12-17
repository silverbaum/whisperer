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

The script installs [uv](https://docs.astral.sh/uv) if needed and then runs
`uv tool install git+https://github.com/silverbaum/whisperer`. Nothing else is required.

**Private repo access?** While the repository is private, the line above returns 404.
If you've been given access and have GitHub SSH keys or the `gh` CLI set up, use:

```bash
gh api repos/silverbaum/whisperer/contents/scripts/install.sh -H "Accept: application/vnd.github.raw" | WHISPERER_REPO=git+ssh://git@github.com/silverbaum/whisperer.git sh
```

**Using a coding agent?** Ask it to "install whisperer from
https://github.com/silverbaum/whisperer". [AGENTS.md](AGENTS.md) tells it the steps
and what you have to do yourself.

Update with `whisperer update` or Settings → Version: it installs the newest release from
GitHub, which whisperer uses from its next start. To uninstall: `whisperer key delete`, then
`uv tool uninstall whisperer`.

## Permissions

macOS asks for three permissions, and they're granted to your terminal app (Terminal,
iTerm, Ghostty…) rather than to whisperer:

- **Microphone**, to record
- **Input Monitoring**, for the global hotkey (you may need to restart the terminal)
- **Accessibility**, to paste into other apps. Without it, the text is left on the
  clipboard for ⌘V.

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
| `s` | settings: language, hotkey, hold-to-talk, cleanup instructions, recording limit… |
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
- Developing: `uv sync`, `uv run whisperer`, `uv run pytest`. See [AGENTS.md](AGENTS.md).
