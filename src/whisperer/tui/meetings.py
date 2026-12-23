"""Meetings in the dashboard: the recording bar, the list of meetings and one meeting's details.
Recording happens in a child process (meeting/session.py); this only shows it."""

from __future__ import annotations

import subprocess
from datetime import datetime
from pathlib import Path
from typing import Callable

from rich.cells import cell_len
from rich.text import Text
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Vertical, VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import DataTable, Footer, Label, Markdown, Static

from ..indicator import SPINNER
from ..meeting import labels, query, store
from .speakers import SpeakersScreen
from .widgets import StateView


def open_path(path: Path, reveal: bool = False) -> None:
    """Open a file in its default app, or show it in Finder. Raises OSError if that fails."""
    tries = [["open", "-R", str(path)]] if reveal else [["open", str(path)], ["open", "-t", str(path)]]
    for cmd in tries:  # -t: the text editor, for a Mac where no app opens .md files
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        if r.returncode == 0:
            return
    raise OSError(r.stderr.strip() or f"could not open {path}")


def clock(seconds: float) -> str:
    m, s = divmod(int(seconds), 60)
    return f"{m // 60}:{m % 60:02d}:{s:02d}" if m >= 60 else f"{m:02d}:{s:02d}"


def _tail(text: str, width: int) -> str:
    """The last words of `text` in at most `width` cells."""
    if cell_len(text) <= width:
        return text
    whole = text
    while text and cell_len(text) >= width:
        text = text[1:]
    if " " in text and not whole[: -len(text)].endswith(" "):
        text = text.split(" ", 1)[1]
    return "…" + text.lstrip()


class MeetingView(StateView):
    """The meeting's own line under the dictation status: level meter and latest transcript."""

    DEFAULT_CSS = """
    MeetingView { height: 3; padding: 0 1; content-align: left middle; display: none; }
    """
    METER_WIDTH = 24

    excerpt: str | None = None
    warning: str | None = None

    def recording(self) -> None:
        self.excerpt = self.warning = None
        self.display = True
        super().recording()

    def working(self, label: str, *, reset_timer: bool = True) -> None:
        self.display = True
        super().working(label, reset_timer=reset_timer)

    def idle(self, hint: str = "") -> None:
        self.display = False
        super().idle(hint)

    def render(self) -> Text:
        import time

        t = time.monotonic() - self._since
        if self.mode == "working":
            return Text.assemble((SPINNER[int(t * 15) % len(SPINNER)], "bold cyan"), f" {self.label} ",
                                 (clock(t), "dim"))
        if self.mode != "recording":
            return Text("")
        dot = "●" if int(t * 2) % 2 == 0 else "○"
        line = Text.assemble((dot, "bold red"), f" meeting {clock(t)} ", ("│", "dim"),
                             ("".join(self._history), "red"), ("│ ", "dim"))
        keys = Text("  shift+m stops", style="dim")
        room = self.content_size.width - line.cell_len - keys.cell_len
        if self.warning:
            line.append(_tail(self.warning, room), style="yellow")
        elif self.excerpt:
            line.append(_tail(self.excerpt, room))
        else:
            line.append(_tail("transcript follows in minutes · FaceTime: only your side", room), style="dim")
        return line + keys


def _cleaned_by(m: store.Meeting) -> str:
    status = m.cleanup_status or ""
    if m.cleanup_model:
        return f"{'partly ' if status.startswith('partial') else ''}cleaned up by {m.cleanup_model}"
    if status.startswith("failed"):
        return "cleanup failed"
    return "cleaned up (model not recorded)" if status else "not cleaned up"


def _cost(m: store.Meeting) -> str:
    return f"${m.cost_stt + m.cost_summary + m.cost_cleanup:.2f}"


class MeetingsScreen(ModalScreen):
    """All meetings, newest first. Modal so that the dashboard's keys (delete!) don't reach the
    dictation history behind it."""

    DEFAULT_CSS = """
    MeetingsScreen { align: center middle; }
    MeetingsScreen > Vertical { width: 95%; height: 90%; border: round $accent; background: $surface; padding: 0 1; }
    MeetingsScreen .title { text-style: bold; }
    MeetingsScreen DataTable { height: 1fr; }
    """
    BINDINGS = [
        Binding("escape,h,q", "close", "Close"),
        Binding("enter,v", "details", "Details", priority=True),
        Binding("M", "app.meeting", "Start/stop meeting", key_display="shift+m"),
    ]

    def __init__(self, copy: Callable[[str, str], None], open_path: Callable[..., None]) -> None:
        super().__init__()
        self._copy, self._open = copy, open_path
        self._meetings: list[store.Meeting] = []

    def compose(self) -> ComposeResult:
        with Vertical():
            yield Label("Meetings", classes="title")
            yield DataTable(cursor_type="row", zebra_stripes=True)
        yield Footer()

    def on_mount(self) -> None:
        table = self.query_one(DataTable)
        for name, width in (("when", 16), ("length", 7), ("cost", 6), ("name", None)):
            table.add_column(name, width=width)
        self.reload()

    def reload(self) -> None:
        table = self.query_one(DataTable)
        at = table.cursor_row
        current = self._meetings[at].id if 0 <= at < len(self._meetings) else None
        self._meetings = store.list_meetings()
        table.clear()
        for m in self._meetings:
            name = Text(query.display_name(m) or "(no name)", no_wrap=True)
            if note := query.attention(m):
                name.append(f"  {note[0]}", style="yellow")
            table.add_row(m.started[:16].replace("T", " "), clock(query.length_s(m)), _cost(m), name)
        ids = [m.id for m in self._meetings]
        if current in ids:
            table.move_cursor(row=ids.index(current))
        n = len(ids)
        self.query_one(".title", Label).update(
            f"Meetings · {n} recorded" if n else "Meetings · none yet, shift+m records one")

    def action_close(self) -> None:
        self.dismiss()

    def action_details(self) -> None:
        at = self.query_one(DataTable).cursor_row
        if 0 <= at < len(self._meetings):
            self.app.push_screen(MeetingDetails(self._meetings[at], self._copy, self._open))

    def on_data_table_row_selected(self) -> None:  # a click
        self.action_details()


class MeetingDetails(ModalScreen):
    DEFAULT_CSS = """
    MeetingDetails { align: center middle; }
    MeetingDetails > VerticalScroll { width: 90%; max-width: 110; height: auto; max-height: 85%;
        border: round $accent; background: $surface; padding: 0 1; }
    MeetingDetails Markdown { padding: 0; margin: 0; }
    """
    BINDINGS = [
        Binding("escape,v,q", "close", "Close"),
        Binding("s", "speakers", "Name speakers"),
        Binding("o", "open('summary')", "Open summary"),
        Binding("t", "open('transcript')", "Open transcript"),
        Binding("f", "reveal", "Show in Finder"),
        Binding("y", "copy", "Copy summary"),
    ]

    def __init__(self, meeting: store.Meeting, copy: Callable[[str, str], None],
                 open_path: Callable[..., None]) -> None:
        super().__init__()
        self.meeting = meeting
        self._copy, self._open = copy, open_path
        self._read()

    def _read(self) -> None:
        meeting = self.meeting
        self.summary = ""
        if meeting.summary_status == "ok":
            try:
                self.summary = meeting.summary_path().read_text(encoding="utf-8", errors="replace").strip()
            except OSError:
                pass
        header = self._header()
        self.header_text = header.plain

    def _header(self) -> Text:
        m = self.meeting
        when = m.started[:16].replace("T", " ")
        if m.ended:
            try:
                when += f"–{datetime.fromisoformat(m.ended):%H:%M}"
            except ValueError:
                pass
        who = list(dict.fromkeys(labels.shown(m, label) for label in m.speakers.values()))
        people = len(who)
        facts = [when, clock(query.length_s(m)), f"{people} speaker{'s' * (people != 1)}" if people else "", _cost(m)]
        t = Text.assemble((query.display_name(m) or m.id, "bold"), "\n", (" · ".join(f for f in facts if f), "dim"),
                          "\n", (f"transcribed by {m.model} · {_cleaned_by(m)} · summary by {m.summary_model}", "dim"))
        if who:
            t.append(f"\nspeakers: {', '.join(who)}")
            t.append("  (s names them)" if any(w in m.speakers.values() for w in who) else "", style="dim")
        if note := query.attention(m):
            what, action = note
            reason = (m.summary_status or "").removeprefix("failed: ") if action == "summarize" else ""
            t.append(f"\n{what}{f' ({reason})' if reason else ''}", style="yellow")
            if action:
                t.append(f"\nto fix it, run: whisperer meetings {action} {m.id}", style="yellow")
        return t

    def compose(self) -> ComposeResult:
        with VerticalScroll():
            yield Static(self._header())
            if self.summary:
                yield Markdown(self.summary, open_links=False)  # it can quote anything said in the meeting
        yield Footer()

    def action_close(self) -> None:
        self.dismiss()

    def reload(self) -> None:
        """Show the meeting as it is on disk now."""
        try:
            self.meeting = store.load_meta(self.meeting.path)
        except (OSError, ValueError, TypeError):
            return  # deleted meanwhile; keep what is shown
        self._read()
        self.refresh(recompose=True)

    def action_speakers(self) -> None:
        if not labels.voices(self.meeting) or not self.meeting.transcript_path().exists():
            self.app.notify("This meeting has no transcribed speakers yet", severity="warning", timeout=4)
            return

        def done(result: str | None) -> None:
            if result is None:
                return
            self.app.reload_meetings()
            if result == "summarize":
                self.app.rewrite_summary(self.meeting.id, query.display_name(self.meeting) or self.meeting.id)
            else:
                self.app.notify("Speaker names saved in the transcript", timeout=4)
        self.app.push_screen(SpeakersScreen(self.meeting), done)

    def _file(self, what: str) -> Path | None:
        """The wanted file, else the other one."""
        files = {"summary": self.meeting.summary_path(), "transcript": self.meeting.transcript_path()}
        return next((p for p in (files.pop(what), *files.values()) if p.exists()), None)

    def _show(self, path: Path | None, **kw) -> None:
        try:
            if path is None:
                raise OSError("this meeting has no transcript or summary yet")
            self._open(path, **kw)
        except (OSError, subprocess.SubprocessError) as e:
            self.app.notify(str(e), severity="error", markup=False)

    def action_open(self, what: str) -> None:
        self._show(self._file(what))

    def action_reveal(self) -> None:
        self._show(self._file("summary") or self.meeting.path, reveal=True)

    def action_copy(self) -> None:
        if self.summary:
            self._copy(self.summary, "the summary")
        else:
            self.app.notify("There is no summary to copy", severity="warning", timeout=3)
