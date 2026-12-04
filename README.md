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
curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/install.sh | sh
```

Then open a new terminal window and run `whisperer`. The first launch asks for your
API key (stored in the macOS Keychain), lets you pick a microphone, and points you to
any macOS permissions that are missing.

The script installs [uv](https://docs.astral.sh/uv) if needed and then runs
`uv tool install git+https://github.com/silverbaum/whisperer`. Nothing else is required.

**Private repo access?** While the repository is private, the line above returns 404.
If you've been given access and have GitHub SSH keys or the `gh` CLI set up, use:

```bash
gh api repos/silverbaum/whisperer/contents/install.sh -H "Accept: application/vnd.github.raw" | WHISPERER_REPO=git+ssh://git@github.com/silverbaum/whisperer.git sh
```

**Using a coding agent?** Ask it to "install whisperer from
https://github.com/silverbaum/whisperer". [AGENTS.md](AGENTS.md) tells it the steps
and what you have to do yourself.

Update with `whisperer update`. To uninstall: `whisperer key delete`, then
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
| `s` | settings: language, hotkey, hold-to-talk, sounds… |
| `v` / `enter` | show / copy the selected dictation |

**Key terms** make a big difference for names. In a test with made-up names, every
model got them all right with key terms and missed some without. They're saved in
`~/.config/whisperer/keyterms.txt` if you'd rather edit the file.

**Cleanup** is off by default. The default cleanup model is fast (about 0.4 s) and
costs a fraction of a cent per hundred dictations, but it sometimes turns casual
Finnish into standard Finnish. Settings → Cleanup guide lets you edit the examples
it follows.

## Models

The model pickers start with a shortlist with prices and notes from a small
Finnish/English test (one speaker, so treat it as a rough guide), and you can type to
search everything OpenRouter offers.

- `microsoft/mai-transcribe-2`, the default: fast and cheap, good on Finnish, masks profanity
- `elevenlabs/scribe-v2`: the most accurate in that test, keeps profanity

`whisperer models` lists them in the terminal.

## More

- `whisperer --help` lists every command: config, history, microphone, benchmarking.
- Settings live in `~/.config/whisperer/config.toml` (`whisperer config edit`).
- History is in `~/.local/share/whisperer/history.jsonl`, readable only by you.
- `whisperer run --plain` prints a simple log instead of the dashboard.
- Developing: `uv sync`, `uv run whisperer`, `uv run pytest`. See [AGENTS.md](AGENTS.md).
