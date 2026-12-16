"""First-run setup: API key, microphone and (only if missing) permissions.
Dismisses with {"device": name-or-"default"} when the user starts dictating."""

from __future__ import annotations

import time
from collections import deque
from typing import Callable

from rich.text import Text
from textual import on, work
from textual.app import ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.message import Message
from textual.screen import Screen
from textual.widgets import Button, Input, Label, OptionList
from textual.widgets.option_list import Option

from .. import credentials, permissions
from ..indicator import level_bar
from .pickers import DEFAULT_ID
from .widgets import pretty_hotkey


class _MicStarted(Message):
    def __init__(self, gen: int, error: str | None) -> None:
        super().__init__()
        self.gen, self.error = gen, error


class _MicStopped(Message):
    def __init__(self, gen: int, peak: int | None, error: str | None, clear: bool) -> None:
        super().__init__()
        self.gen, self.peak, self.error, self.clear = gen, peak, error, clear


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
    OnboardingScreen #mic-test-row { height: 3; margin-top: 1; }
    OnboardingScreen #mic-test-row Button { width: auto; margin-right: 1; }
    OnboardingScreen #mic-meter { width: 1fr; padding: 1 0; }
    OnboardingScreen #perm-box { height: auto; border: round $warning; padding: 0 1; margin-top: 1; }
    OnboardingScreen .perm-row { height: 3; }
    OnboardingScreen .perm-row Label { width: 1fr; padding: 1 0; }
    OnboardingScreen .perm-row Button { width: auto; }
    OnboardingScreen #start { margin-top: 1; width: 100%; }
    """

    MIC_TEST_SECONDS = 4.0
    METER_WIDTH = 24

    def __init__(self, *, hotkey: str, device: str | None,
                 api_key: Callable[[], tuple[str | None, str | None]] = credentials.api_key,
                 check_key: Callable[[str], credentials.KeyCheck] = credentials.check_api_key,
                 save_key: Callable[[str], None] = credentials.save_api_key,
                 list_inputs: Callable | None = None,
                 check_permissions: Callable[[], list] = lambda: permissions.missing(),
                 request_permission: Callable[[str], None] = lambda k: permissions.request(k),
                 start_mic_test: Callable[[str | None, Callable[[str | None], None]], None] | None = None,
                 stop_mic_test: Callable[[Callable[[int | None, str | None], None] | None], None] | None = None,
                 mic_level: Callable[[], float] | None = None,
                 test_recorder: Callable[[], object] | None = None) -> None:
        super().__init__()
        self.hotkey, self.device = hotkey, device
        self._api_key, self._check_key, self._save_key = api_key, check_key, save_key
        self._list_inputs = list_inputs
        self._check_permissions, self._request_permission = check_permissions, request_permission
        self._start_mic_test = start_mic_test
        self._stop_mic_test_fn = stop_mic_test
        self._mic_level = mic_level
        self._test_recorder = test_recorder
        self._local_engine = None  # created only if no engine mic-test hooks were supplied
        self.has_key = self._api_key()[0] is not None
        self.missing: list = []
        self._timer = None
        self._mic_state = "idle"  # idle | starting | running | stopping
        self._mic_gen = 0
        self._mic_timer = None
        self._mic_since = 0.0
        self._mic_bars: deque[str] = deque(" " * self.METER_WIDTH, maxlen=self.METER_WIDTH)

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
            with Horizontal(id="mic-test-row"):
                yield Button("Test mic", id="test-mic")
                yield Label("", id="mic-meter", classes="muted")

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

    @on(OptionList.OptionHighlighted, "#mics")
    def _mic_highlighted(self) -> None:
        if self._mic_state in ("starting", "running"):
            self._stop_mic_test(clear=True)

    def _mic_runner(self):
        """Return (start_fn, stop_fn, level_fn) backed by an Engine audio thread
        with START_DEADLINE / STOP_DEADLINE so CoreAudio never runs on the UI thread."""
        if self._start_mic_test is not None and self._stop_mic_test_fn is not None:
            return self._start_mic_test, self._stop_mic_test_fn, self._mic_level or (lambda: 0.0)
        if self._local_engine is None:
            from ..engine import Engine, Settings, _default_resolve_device
            rec = self._test_recorder() if self._test_recorder is not None else None
            resolve_fn = (lambda _: None) if self._test_recorder is not None else _default_resolve_device
            self._local_engine = Engine(
                Settings(model=""), lambda _: None, recorder=rec,
                resolve_device=resolve_fn, sound=lambda *_: None,
            )
        eng = self._local_engine
        return eng.start_mic_test, eng.stop_mic_test, (lambda: eng.level)

    def _post_ui(self, msg: Message) -> None:
        """Deliver a mic-test result from the audio thread without blocking it."""
        try:
            self.post_message(msg)
        except RuntimeError:  # loop closed during shutdown
            pass

    @on(Button.Pressed, "#test-mic")
    def _toggle_mic_test(self) -> None:
        if self._mic_state in ("starting", "running"):
            self._stop_mic_test()
            return
        spec = self.chosen_device()
        start_fn, _, _ = self._mic_runner()
        self._mic_gen += 1
        gen = self._mic_gen
        self._mic_state = "starting"
        self.query_one("#test-mic", Button).label = "Stop test"
        self.query_one("#mic-meter", Label).update(Text("Opening mic…", style="dim"))
        start_fn(None if spec == "default" else spec, lambda err: self._post_ui(_MicStarted(gen, err)))

    @on(_MicStarted)
    def _mic_started(self, msg: _MicStarted) -> None:
        if msg.gen != self._mic_gen or not self.is_attached or not self.query("#test-mic"):
            return
        if msg.error:
            self._mic_state = "idle"
            self.query_one("#test-mic", Button).label = "Test mic"
            self.query_one("#mic-meter", Label).update(Text(f"Could not open mic: {msg.error}", style="red"))
            return
        self._mic_state = "running"
        self._mic_since = time.monotonic()
        self._mic_bars = deque(" " * self.METER_WIDTH, maxlen=self.METER_WIDTH)
        self._mic_timer = self.set_interval(1 / 15, self._tick_mic_test)
        self._tick_mic_test()

    def _tick_mic_test(self) -> None:
        if self._mic_state != "running":
            return
        elapsed = time.monotonic() - self._mic_since
        if elapsed >= self.MIC_TEST_SECONDS:
            self._stop_mic_test()
            return
        _, _, level_fn = self._mic_runner()
        self._mic_bars.append(level_bar(level_fn()))
        rem = max(0.0, self.MIC_TEST_SECONDS - elapsed)
        self.query_one("#mic-meter", Label).update(Text.assemble(
            ("│", "dim"), ("".join(self._mic_bars), "green"), ("│", "dim"),
            (f" speak now… {rem:.0f}s", "dim"),
        ))

    def _stop_mic_test(self, *, clear: bool = False, update_ui: bool = True) -> None:
        if self._mic_timer is not None:
            self._mic_timer.stop()
            self._mic_timer = None
        if self._mic_state in ("idle", "stopping"):
            return
        self._mic_gen += 1
        gen = self._mic_gen
        self._mic_state = "stopping"
        if update_ui and self.is_attached and self.query("#test-mic"):
            self.query_one("#test-mic", Button).label = "Test mic"
            if clear:
                self.query_one("#mic-meter", Label).update("")
        _, stop_fn, _ = self._mic_runner()
        if update_ui:
            stop_fn(lambda peak, err: self._post_ui(_MicStopped(gen, peak, err, clear)))
        else:
            stop_fn(None)

    @on(_MicStopped)
    def _mic_stopped(self, msg: _MicStopped) -> None:
        if msg.gen == self._mic_gen:
            self._mic_state = "idle"
        if msg.gen != self._mic_gen or not self.is_attached or not self.query("#test-mic"):
            return
        self.query_one("#test-mic", Button).label = "Test mic"
        meter = self.query_one("#mic-meter", Label)
        if msg.error:
            meter.update(Text(f"Mic test failed: {msg.error}", style="red"))
        elif msg.clear:
            meter.update("")
        elif msg.peak is not None and msg.peak > 0:
            meter.update(Text("✓ Mic heard audio.", style="green"))
        elif msg.peak is not None:
            meter.update(Text("No audio heard — check the mic or macOS Microphone permission.", style="yellow"))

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

    def on_unmount(self) -> None:
        self._stop_mic_test(clear=True, update_ui=False)
        if self._timer is not None:
            self._timer.stop()
            self._timer = None

    @on(Button.Pressed, "#start")
    def _start(self) -> None:
        if self.has_key:
            self._stop_mic_test(clear=True)
            if self._timer is not None:
                self._timer.stop()
            self.dismiss({"device": self.chosen_device()})
