"""Name a meeting's speakers: one card per voice with things it said. Saves the names itself and
dismisses with "saved", "summarize" (saved, and the summary should be written again) or None."""

from __future__ import annotations

from rich.text import Text
from textual import on
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import Button, Checkbox, Input, Label, Static

from ..meeting import labels, query, store
from ..meeting.speakers import stamp

SAMPLE_CHARS = 180
_WHERE = {"mic": "on your microphone", "call": "on the call"}


class SpeakersScreen(ModalScreen):
    DEFAULT_CSS = """
    SpeakersScreen { align: center middle; }
    SpeakersScreen > Vertical { width: 90%; max-width: 110; height: 90%;
        border: round $accent; background: $surface; padding: 0 1; }
    SpeakersScreen .title { text-style: bold; }
    SpeakersScreen .help { width: 100%; color: $text-muted; }
    SpeakersScreen #voices { height: 1fr; }
    SpeakersScreen .voice { height: auto; margin-top: 1; }
    SpeakersScreen .voice Horizontal { height: 3; }
    SpeakersScreen .voice Input { width: 1fr; }
    SpeakersScreen #buttons { height: 3; margin-top: 1; }
    SpeakersScreen #buttons Button { margin-right: 1; min-width: 8; }
    """
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, meeting: store.Meeting) -> None:
        super().__init__()
        self.meeting = meeting
        self.voices = labels.voices(meeting)

    def compose(self) -> ComposeResult:
        m = self.meeting
        with Vertical():
            yield Label(Text(f"Who is who? · {query.display_name(m) or m.id}"), classes="title")
            yield Label("Type a name under each voice, or tick Me. The same name twice means the same person; "
                        "empty keeps the number.", classes="help", id="hint")
            with VerticalScroll(id="voices", can_focus=False):
                for i, v in enumerate(self.voices):
                    me = v.label in (m.you or [])
                    with Vertical(classes="voice"):
                        yield Static(self._about(v))
                        with Horizontal():
                            yield Input(m.names.get(v.label, ""), placeholder=f"name of {v.label}",
                                        max_length=labels.MAX_NAME, disabled=me, id=f"name-{i}")
                            yield Checkbox("Me", me, id=f"me-{i}")
            with Horizontal(id="buttons"):
                yield Button("Guess which is me", id="guess")
                yield Button("Save", variant="primary", id="save")
                yield Button("Save + rewrite summary", id="summarize")
                yield Button("Cancel", id="cancel")

    @staticmethod
    def _about(v: labels.Voice) -> Text:
        s = int(v.seconds)
        where = _WHERE.get(next(iter(v.sides)), "") if len(v.sides) == 1 else ""
        t = Text.assemble((v.label, "bold cyan"),
                          (f"  spoke {s // 60}:{s % 60:02d}{f' · {where}' if where else ''}", "dim"))
        for at, text in v.samples:
            t.append(f"\n {stamp(at)} ", style="dim")
            t.append(text if len(text) <= SAMPLE_CHARS else text[: SAMPLE_CHARS - 1].rstrip() + "…")
        return t

    @on(Checkbox.Changed)
    def _me(self, event: Checkbox.Changed) -> None:
        self.query_one(f"#name-{event.checkbox.id.removeprefix('me-')}", Input).disabled = event.value

    @on(Input.Submitted)
    def _next(self) -> None:
        self.focus_next(Input if self.focused is not self.query(Input).last() else "#save")

    @on(Button.Pressed, "#guess")
    def _guess(self) -> None:
        who, sure = labels.guess_you(self.meeting)
        hint = self.query_one("#hint", Label)
        if who is None:
            hint.update("Can't guess: no voice was clearly on your microphone. Tick Me yourself.")
            return
        for i, v in enumerate(self.voices):
            box = self.query_one(f"#me-{i}", Checkbox)
            box.value = v.label == who
            if box.value:
                box.scroll_visible()
        hint.update(f"{who} is probably you: the only voice on your microphone during a call." if sure else
                    f"{who} might be you: they spoke most into your microphone. Check what they said.")

    def _save(self) -> bool:
        me = [v.label for i, v in enumerate(self.voices) if self.query_one(f"#me-{i}", Checkbox).value]
        names = {v.label: self.query_one(f"#name-{i}", Input).value for i, v in enumerate(self.voices)
                 if v.label not in me}
        held = store.acquire(self.meeting)
        if held is None:
            self.app.notify("This meeting is still being processed; try again when it is done",
                            severity="warning")
            return False
        try:
            meeting = store.load_meta(self.meeting.path)
            if meeting.speakers != self.meeting.speakers:
                raise ValueError("the speakers were matched again meanwhile; open the meeting again")
            # None (not known) stays None: ticking nobody isn't the same as saying it was nobody.
            you = me if me or meeting.you is not None else None
            if not labels.assign(meeting, you=you, names=names):
                self.app.notify("transcript.md has been edited, so its labels stay; "
                                f"`whisperer meetings clean {meeting.id}` writes it again",
                                severity="warning", timeout=10, markup=False)
        except (OSError, ValueError) as e:
            self.app.notify(f"Names not saved: {e}", severity="error", markup=False)
            return False
        finally:
            held.close()
        return True

    def action_cancel(self) -> None:
        self.dismiss(None)

    def action_save(self) -> None:
        if self._save():
            self.dismiss("saved")

    @on(Button.Pressed, "#save")
    def _save_pressed(self) -> None:
        self.action_save()

    @on(Button.Pressed, "#summarize")
    def _summarize_pressed(self) -> None:
        if self._save():
            self.dismiss("summarize")

    @on(Button.Pressed, "#cancel")
    def _cancel_pressed(self) -> None:
        self.action_cancel()
