"""First-run setup: API key, microphone and (only if missing) permissions.
Dismisses with {"device": name-or-"default"} when the user starts dictating."""

from __future__ import annotations

from typing import Callable

from rich.text import Text
from textual import on, work
from textual.app import ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.screen import Screen
from textual.widgets import Button, Input, Label, OptionList
from textual.widgets.option_list import Option

from .. import credentials, permissions
from .pickers import DEFAULT_ID
from .widgets import pretty_hotkey


class OnboardingScreen(Screen):
    DEFAULT_CSS = """
    OnboardingScreen { align: center top; }
    OnboardingScreen VerticalScroll { width: 90; max-width: 100%; padding: 1 2; }
    OnboardingScreen Label { width: 100%; }
    OnboardingScreen .h1 { text-style: bold; color: $accent; }
    OnboardingScreen .h2 { text-style: bold; margin-top: 1; }
    OnboardingScreen .muted { color: $text-muted; }
    OnboardingScreen .ok { color: $success; }
    OnboardingScreen .bad { color: $error; }
    OnboardingScreen Horizontal { height: auto; }
    OnboardingScreen #key-input { width: 1fr; }
    OnboardingScreen #mics { height: auto; max-height: 8; border: round $panel; }
    OnboardingScreen #perm-box { height: auto; border: round $warning; padding: 0 1; margin-top: 1; }
    OnboardingScreen .perm-row { height: 3; }
    OnboardingScreen .perm-row Label { width: 1fr; padding: 1 0; }
    OnboardingScreen .perm-row Button { width: auto; }
    OnboardingScreen #start { margin-top: 1; width: 100%; }
    """

    def __init__(self, *, hotkey: str, device: str | None,
                 api_key: Callable[[], tuple[str | None, str | None]] = credentials.api_key,
                 check_key: Callable[[str], credentials.KeyCheck] = credentials.check_api_key,
                 save_key: Callable[[str], None] = credentials.save_api_key,
                 list_inputs: Callable | None = None,
                 check_permissions: Callable[[], list] = lambda: permissions.missing(),
                 request_permission: Callable[[str], None] = lambda k: permissions.request(k)) -> None:
        super().__init__()
        self.hotkey, self.device = hotkey, device
        self._api_key, self._check_key, self._save_key = api_key, check_key, save_key
        self._list_inputs = list_inputs
        self._check_permissions, self._request_permission = check_permissions, request_permission
        self.has_key = self._api_key()[0] is not None
        self.missing: list = []
        self._timer = None

    # ------------------------------------------------------------ layout

    def compose(self) -> ComposeResult:
        with VerticalScroll():
            yield Label("Welcome to whisperer", classes="h1")
            yield Label("Dictate into any app: press a hotkey, speak, press it again, and the text "
                        "is typed where your cursor is.", classes="muted")

            yield Label("1. OpenRouter API key", classes="h2")
            key, source = self._api_key()
            if key:
                where = "environment variable" if source == "env" else "Keychain"
                yield Label(f"✓ Found {credentials.mask(key)} in the {where}.", classes="ok", id="key-status")
            else:
                yield Label(f"whisperer sends audio to OpenRouter. Create a key at {credentials.KEYS_URL} "
                            "and paste it here; it's stored in your macOS Keychain.", classes="muted")
                with Horizontal():
                    yield Input(placeholder="sk-or-v1-…", password=True, id="key-input")
                    yield Button("Check & save", id="key-save", variant="primary")
                yield Label("", id="key-status")

            yield Label("2. Microphone", classes="h2")
            yield Label("The built-in mic usually beats a Bluetooth headset, which drops to call quality.",
                        classes="muted")
            yield OptionList(id="mics")

            yield Vertical(id="perm-box")

            yield Label(f"3. Then press {pretty_hotkey(self.hotkey)} in any app, speak, and press it again.",
                        classes="h2")
            yield Button("Start dictating", id="start", variant="success", disabled=not self.has_key)

    def on_mount(self) -> None:
        self._fill_mics()
        self.refresh_permissions()
        (self.query_one("#key-input", Input) if not self.has_key else self.query_one("#mics", OptionList)).focus()

    # ------------------------------------------------------------ key

    @on(Button.Pressed, "#key-save")
    @on(Input.Submitted, "#key-input")
    def _key_submitted(self) -> None:
        key = self.query_one("#key-input", Input).value.strip()
        status = self.query_one("#key-status", Label)
        if not key:
            status.update(Text("Paste your key first.", style="red"))
            return
        status.update(Text("Checking with OpenRouter…", style="dim"))
        self.query_one("#key-save", Button).disabled = True
        self._check_and_save(key)

    @work(thread=True, exclusive=True)
    def _check_and_save(self, key: str) -> None:
        check = self._check_key(key)
        error = None
        if check.ok:
            try:
                self._save_key(key)
            except credentials.CredentialError as e:
                error = str(e)
        self.app.call_from_thread(self._key_done, check, error)

    def _key_done(self, check: credentials.KeyCheck, error: str | None) -> None:
        status = self.query_one("#key-status", Label)
        self.query_one("#key-save", Button).disabled = False
        if not check.ok:
            status.update(Text(f"✗ That key didn't work: {check.error}", style="red"))
            return
        if error:
            status.update(Text(f"✗ The key works, but {error}", style="red"))
            return
        status.update(Text(f"✓ Saved to the Keychain ({check.summary()}).", style="green"))
        self.has_key = True
        self.query_one("#start", Button).disabled = False
        self.query_one("#mics", OptionList).focus()

    # ------------------------------------------------------------ microphone

    def _fill_mics(self) -> None:
        from ..devices import list_inputs, resolve

        devices = (self._list_inputs or (lambda: list_inputs(refresh=True)))()
        chosen = None
        if self.device and self.device.casefold() != "default":
            chosen = next((d for d in devices if d.name == self.device), None)
            if chosen is None and self._list_inputs is None:
                chosen = resolve(self.device)
        mics = self.query_one("#mics", OptionList)
        system = next((d.name for d in devices if d.is_default), "none")
        mics.add_option(Option(Text.assemble("System default ", (f"({system})", "dim")), id=DEFAULT_ID))
        for d in devices:
            mics.add_option(Option(d.name, id=d.name))
        names = [DEFAULT_ID] + [d.name for d in devices]
        mics.highlighted = names.index(chosen.name) if chosen and chosen.name in names else 0

    def chosen_device(self) -> str:
        mics = self.query_one("#mics", OptionList)
        if mics.highlighted is None:
            return "default"
        opt = mics.get_option_at_index(mics.highlighted)
        return "default" if opt.id == DEFAULT_ID else opt.id

    @on(OptionList.OptionSelected, "#mics")
    def _mic_selected(self) -> None:
        self.query_one("#start", Button).focus()

    # ------------------------------------------------------------ permissions

    def refresh_permissions(self) -> None:
        """Only missing permissions are listed; the box vanishes when none are."""
        missing = self._check_permissions()
        if [p.key for p in missing] == [p.key for p in self.missing] and self._timer is not None:
            return
        self.missing = missing
        box = self.query_one("#perm-box", Vertical)
        box.remove_children()
        box.display = bool(missing)
        if missing:
            box.mount(Label(f"macOS needs to allow {permissions.host_app()} (the app running whisperer):"))
            for p in missing:
                box.mount(Horizontal(Label(f"{p.name}, for {p.why}"),
                                     Button("Open settings", id=f"perm-{p.key}"), classes="perm-row"))
            if self._timer is None:
                self._timer = self.set_interval(2, self.refresh_permissions)
        elif self._timer is not None:
            self._timer.stop()
            self._timer = None

    @on(Button.Pressed)
    def _perm_button(self, event: Button.Pressed) -> None:
        if event.button.id and event.button.id.startswith("perm-"):
            self._request_permission(event.button.id.removeprefix("perm-"))

    # ------------------------------------------------------------ done

    @on(Button.Pressed, "#start")
    def _start(self) -> None:
        if self.has_key:
            if self._timer is not None:
                self._timer.stop()
            self.dismiss({"device": self.chosen_device()})
