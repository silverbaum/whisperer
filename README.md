# whisperer

Dictation for macOS.

Speech goes to a speech-to-text model on [OpenRouter](https://openrouter.ai), so you
can pick any of them and pay per use (the default costs $0.10 per hour of
audio). An optional cleanup step removes the "umm"s and applies corrections like
"Tuesday, no wait, Wednesday" before the text is inserted.

You need a Mac and an [OpenRouter API key](https://openrouter.ai/keys).

## Install

**Using a coding agent?** Ask it to “install whisperer from https://github.com/silverbaum/whisperer”.

```bash
curl -LsSf https://raw.githubusercontent.com/silverbaum/whisperer/main/scripts/install.sh | sh
```

Then open a new terminal window (or refresh your environment) and run `whisperer`.
To uninstall: `whisperer key delete`, then `rm ~/.local/bin/whisperer`.

## Permissions

macOS asks for three permissions, and they're granted to your terminal app (Terminal,
Ghostty…) rather than to whisperer:

- **Microphone**, to record
- **Input Monitoring**, for the global hotkey
- **Accessibility**, to paste into other apps. Without it, the text is left on the
  clipboard for ⌘V.

Recording meetings (`shift+m` in the dashboard or `whisperer meetings start`) also needs
**Screen & System Audio Recording** (or **System Audio Recording Only**) for your terminal app.
Dictation never asks for it, and starting a meeting opens the pane if it's missing. If a recording
says only silence came from other apps although you heard them, remove the terminal app from that
list with − and add it again.

## Using it

The default hotkey is **ctrl+option+space**. Press it to start, press again to stop.
The dashboard shows the recording, recent dictations and their cost. The keybindings are listed on screen.

**Key terms** make a big difference for names or uncommon words. In a test with made-up names, every
model that supports them got them all right with key terms and missed some without.

**Cleanup** is off by default, and with the default transcription model you
usually won't need it. It's worth turning on with cheaper, less accurate models.
It rewrites the dictation closer to what you'd have typed: fillers and false starts are removed,
spoken corrections ("Tuesday, no wait, Wednesday") are applied, while the core meaning should stay.

## Models

The model pickers start with a shortlist with prices and notes from a small
mixed Finnish/English test, and you can type to search all OpenRouter STT models.
Cohere Transcribe 2 Nano is a fast, low-cost option for English-only dictation.

## More

- Settings live in `~/.config/whisperer/config.toml` (`whisperer config edit`).
- History is in `~/.local/share/whisperer/history.jsonl`, readable only by you.
- Meetings (macOS 15 or newer) record your microphone and everything the Mac plays, including FaceTime calls.

- Meetings MCP: `whisperer mcp` runs a read-only [MCP](https://modelcontextprotocol.io) server on stdio, so an
  agent can read your recorded meetings (transcripts, summaries, action items). Install:

  - `whisperer mcp install` registers it with Claude Code
  - Codex CLI, in `~/.codex/config.toml`:
    ```toml
    [mcp_servers.whisperer]
    command = "whisperer"
    args = ["mcp"]
    ```
