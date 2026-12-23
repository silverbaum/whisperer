"""Modal pickers for models and microphones. Each returns the chosen value
(or None when cancelled) via `dismiss`."""

from __future__ import annotations

from typing import Callable

from rich.text import Text
from textual import on, work
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Vertical
from textual.screen import ModalScreen
from textual.widgets import Input, Label, OptionList
from textual.widgets.option_list import Option

from .. import catalog

PICKER_CSS = """
Picker {
    align: center middle;
}
Picker > Vertical {
    width: 96;
    max-width: 100%;
    height: 80%;
    border: round $accent;
    background: $surface;
    padding: 0 1;
}
Picker .title { text-style: bold; padding: 1 0 0 0; }
Picker .hint { color: $text-muted; }
Picker OptionList { height: 1fr; border: none; }
Picker Input { margin: 1 0 0 0; }
"""


class Picker(ModalScreen):
    """Base: a title, an optional search box and an option list."""

    DEFAULT_CSS = PICKER_CSS
    BINDINGS = [Binding("escape", "cancel", "Cancel")]

    def __init__(self, title: str, hint: str = "", searchable: bool = False) -> None:
        super().__init__()
        self.title_text, self.hint_text, self.searchable = title, hint, searchable

    def compose(self) -> ComposeResult:
        with Vertical():
            yield Label(self.title_text, classes="title")
            yield Label(self.hint_text, classes="hint", id="hint")
            if self.searchable:
                yield Input(placeholder="type to search every model…", id="search")
            yield OptionList(id="options")

    def action_cancel(self) -> None:
        self.dismiss(None)

    @on(OptionList.OptionSelected)
    def _chosen(self, event: OptionList.OptionSelected) -> None:
        self.dismiss(event.option.id)


FOLLOW_ID = "__follow__"


class ModelPicker(Picker):
    """Curated models first, then every OpenRouter model; type to search. With `follow` (a text)
    the first choice is no model of its own, returned as FOLLOW_ID."""

    def __init__(self, kind: catalog.Kind, current: str | None,
                 fetch: Callable = catalog.fetch_models, follow: str | None = None,
                 what: str | None = None) -> None:
        self.tested = "tested by us" if what is None else f"tested by us for cleanup, not for the {what}"
        what = what or ("transcription" if kind == "stt" else "cleanup")
        super().__init__(f"Choose the {what} model", "loading models from OpenRouter…", searchable=True)
        self.kind, self.current, self.fetch = kind, current, fetch
        self.follow = follow
        self.models: list[catalog.ModelInfo] = []

    def on_mount(self) -> None:
        self.query_one("#search", Input).focus()
        self._load()

    @work(thread=True, exclusive=True)
    def _load(self) -> None:
        models, source = self.fetch(self.kind)
        self.app.call_from_thread(self._loaded, models, source)

    def _loaded(self, models: list[catalog.ModelInfo], source: str) -> None:
        self.models = catalog.shortlist_first(self.kind, models, self.current)
        note = {"live": "", "cache": " (cached list)", "stale cache": " (offline: last saved list)",
                "offline": " (offline: shortlist only)"}[source]
        self.query_one("#hint", Label).update(
            f"★ = {self.tested} · ● = in use · prices per hour of audio or per million tokens{note}")
        self._show(self.query_one("#search", Input).value)

    @on(Input.Changed, "#search")
    def _search(self, event: Input.Changed) -> None:
        self._show(event.value)

    @on(Input.Submitted, "#search")
    def _submit(self) -> None:
        options = self.query_one("#options", OptionList)
        if options.option_count:
            options.highlighted = options.highlighted or 0
            options.action_select()

    def _show(self, query: str) -> None:
        if not self.models:
            return
        shown = catalog.search(self.models, query) if query.strip() else \
            [m for m in self.models if m.curated or m.id == self.current] + \
            [m for m in self.models if not (m.curated or m.id == self.current)][:30]
        options = self.query_one("#options", OptionList)
        options.clear_options()
        shown = shown[:200]
        ids = [m.id for m in shown]
        if self.follow and not query.strip():
            ids.insert(0, FOLLOW_ID)
            mark = "  " if self.current else "● "
            options.add_option(Option(Text.assemble((mark, "bold green"), self.follow), id=FOLLOW_ID))
        options.add_options(Option(self._label(m), id=m.id) for m in shown)
        if options.option_count:
            # Start on the model in use, so Enter keeps it instead of picking row 0.
            options.highlighted = ids.index(self.current) if self.current in ids and not query.strip() else 0

    def _label(self, m: catalog.ModelInfo) -> Text:
        mark = ("● ", "bold green") if m.id == self.current else (("★ ", "yellow") if m.curated else "  ")
        note = ", ".join(x for x in ("default" if m.default else "", m.note) if x)
        return Text.assemble(mark, (m.id, "bold" if m.curated else ""), "  ", (m.price, "cyan"),
                             ("  " + note if note else "", "dim"))

    def on_key(self, event) -> None:
        # Arrow keys move through the list while typing in the search box.
        if event.key in ("down", "up") and self.focused is self.query_one("#search", Input):
            options = self.query_one("#options", OptionList)
            if event.key == "down":
                options.action_cursor_down()
            else:
                options.action_cursor_up()
            event.prevent_default()
            event.stop()


DEFAULT_ID = "__system_default__"


class MicPicker(Picker):
    def __init__(self, current: str | None, list_inputs: Callable | None = None) -> None:
        super().__init__("Choose the microphone",
                         "Bluetooth headset mics often drop to low quality; the built-in mic is usually better.")
        self.current = current
        self._list_inputs = list_inputs

    def on_mount(self) -> None:
        from ..devices import list_inputs, resolve

        lister = self._list_inputs or (lambda: list_inputs(refresh=True))
        devices = lister()
        chosen = resolve(self.current) if self._list_inputs is None else None
        options = self.query_one("#options", OptionList)
        system = next((d.name for d in devices if d.is_default), "none")
        options.add_option(Option(Text.assemble(
            ("● " if chosen is None else "  "), "System default ", (f"({system})", "dim")), id=DEFAULT_ID))
        current_row = 0
        for i, d in enumerate(devices, start=1):
            mine = chosen is not None and d.index == chosen.index
            current_row = i if mine else current_row
            options.add_option(Option(f"{'● ' if mine else '  '}{d.name}", id=d.name))
        options.highlighted = current_row
        options.focus()
