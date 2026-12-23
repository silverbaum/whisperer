"""Settings for meetings, opened from the settings screen. Dismisses with a dict of changed
values (config keys → new values), or None when cancelled. Not part of the dictation engine's
Settings: the meeting process reads config.toml itself."""

from __future__ import annotations

from textual import on
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Grid, Horizontal, Vertical
from textual.screen import ModalScreen
from textual.widgets import Button, Input, Label, Switch

from ..catalog import fetch_models
from ..config import OPTIONS, resolve
from .pickers import FOLLOW_ID, ModelPicker
from .settings import SETTINGS_CSS

SWITCHES = ("meeting_cleanup", "meeting_label_you")
MODELS = ("meeting_cleanup_model", "meeting_summary_model")
KEYS = (*SWITCHES, *MODELS, "meeting_summary_instructions")


class MeetingSettingsScreen(ModalScreen):
    DEFAULT_CSS = SETTINGS_CSS.replace("SettingsScreen", "MeetingSettingsScreen")
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, dictation_model: str) -> None:
        super().__init__()
        self.old = {k: resolve(k)[0] for k in KEYS}
        default = OPTIONS["meeting_summary_model"].default
        # What each model falls back to when it has no setting of its own.
        self._follow = {"meeting_cleanup_model": f"same as dictation ({dictation_model})",
                        "meeting_summary_model": f"default ({default})"}
        if self.old["meeting_summary_model"] == default:
            self.old["meeting_summary_model"] = None
        self._models: dict[str, str | None] = {k: self.old[k] for k in MODELS}

    def compose(self) -> ComposeResult:
        with Vertical():
            yield Label("Meeting settings", classes="title")
            with Grid():
                yield Label("Clean up transcript")
                yield Switch(self.old["meeting_cleanup"], id="meeting_cleanup")
                yield Label("Cleanup model")
                yield Button(self._model_label("meeting_cleanup_model"), id="meeting_cleanup_model")
                yield Label("Summary model")
                yield Button(self._model_label("meeting_summary_model"), id="meeting_summary_model")
                yield Label("Summary instructions")
                yield Input(self.old["meeting_summary_instructions"] or "",
                            placeholder="extra rule, e.g. list decisions first", id="meeting_summary_instructions")
                yield Label("Label me as You")
                yield Switch(self.old["meeting_label_you"], id="meeting_label_you")
            yield Label("You is only labelled automatically when yours was clearly the only voice on the "
                        "microphone during a call. To name speakers: h, open a meeting, then s.\n"
                        "Changes apply from the next meeting.", classes="help")
            with Horizontal(id="buttons"):
                yield Button("Cancel", id="cancel")
                yield Button("Save", variant="primary", id="save")

    def _model_label(self, key: str) -> str:
        return self._models[key] or self._follow[key]

    @on(Button.Pressed, "#meeting_cleanup_model, #meeting_summary_model")
    def _pick_model(self, event: Button.Pressed) -> None:
        key = event.button.id

        def chosen(model: str | None) -> None:
            if model is not None:  # None: cancelled
                self._models[key] = None if model == FOLLOW_ID else model
                event.button.label = self._model_label(key)
        follow = self._follow[key]
        self.app.push_screen(ModelPicker("cleanup", self._models[key],
                                         fetch=getattr(self.app, "_fetch_models", fetch_models),
                                         follow=follow[0].upper() + follow[1:],
                                         what="summary" if key == "meeting_summary_model" else None), chosen)

    def changes(self) -> dict:
        new = {**{k: self.query_one(f"#{k}", Switch).value for k in SWITCHES}, **self._models,
               "meeting_summary_instructions":
                   self.query_one("#meeting_summary_instructions", Input).value.strip() or None}
        return {k: v for k, v in new.items() if v != self.old[k]}

    def action_cancel(self) -> None:
        self.dismiss(None)

    def action_save(self) -> None:
        self.dismiss(self.changes())

    @on(Button.Pressed, "#cancel")
    def _cancel(self) -> None:
        self.action_cancel()

    @on(Button.Pressed, "#save")
    def _save(self) -> None:
        self.action_save()
