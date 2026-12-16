"""First-run onboarding screen (fake key check, Keychain, mics and permissions)."""

from textual.widgets import Input

from test_tui import make_app
from whisperer.credentials import KeyCheck
from whisperer.permissions import PERMISSIONS
from whisperer.tui.onboarding import OnboardingScreen

GOOD = "sk-or-v1-good-key-1234"


def onboarding_app(key=None, missing=None, **kw):
    store = {"key": key, "saved": []}

    def check(k):
        return KeyCheck(True, usage=0.0, limit_remaining=5.0) if k == GOOD else KeyCheck(False, "HTTP 401: User not found.")

    def save(k):
        store["saved"].append(k)
        store["key"] = k

    app, saved, holder = make_app(missing=missing, **kw)
    app.onboarding = True
    app._onboarding_kwargs = dict(api_key=lambda: (store["key"], "keychain" if store["key"] else None),
                                  check_key=check, save_key=save)
    return app, saved, holder, store


def label(screen, selector):
    return str(screen.query_one(selector).render())


async def test_requires_a_working_key_then_saves_mic():
    app, saved, _, store = onboarding_app()
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.pause()
        screen = app.screen
        assert isinstance(screen, OnboardingScreen)
        assert screen.query_one("#start").disabled
        screen.query_one("#key-input", Input).value = "sk-or-v1-wrong"
        await pilot.click("#key-save")
        await pilot.pause(0.3)
        assert "didn't work" in label(screen, "#key-status")
        assert store["saved"] == [] and screen.query_one("#start").disabled
        screen.query_one("#key-input", Input).value = GOOD
        await pilot.click("#key-save")
        await pilot.pause(0.3)
        assert store["saved"] == [GOOD]
        assert "Saved to the Keychain" in label(screen, "#key-status")
        assert not screen.query_one("#start").disabled
        screen.query_one("#mics").highlighted = 2  # System default, MacBook Air Microphone, USB Mic
        await pilot.click("#start")
        await pilot.pause()
        assert not isinstance(app.screen, OnboardingScreen)
        assert app.settings.device == "USB Mic" and ("device", "USB Mic") in saved


async def test_existing_key_and_default_mic():
    app, saved, _, _ = onboarding_app(key="sk-or-v1-existing-abcd")
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.pause()
        screen = app.screen
        assert "Found sk-or-v1-…abcd" in label(screen, "#key-status")
        assert not screen.query(Input)  # no key box when a key exists
        assert not screen.query_one("#perm-box").display  # nothing missing: no permission clutter
        await pilot.click("#start")
        await pilot.pause()
        assert app.settings.device is None and ("device", "default") in saved


async def test_lists_only_missing_permissions_until_granted():
    app, _, holder, _ = onboarding_app(key="sk-or-v1-existing-abcd", missing=[PERMISSIONS["accessibility"]])
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.pause()
        screen = app.screen
        box = screen.query_one("#perm-box")
        assert box.display
        assert screen.query("#perm-accessibility") and not screen.query("#perm-microphone")
        await pilot.click("#perm-accessibility")
        assert holder["requested"] == ["accessibility"]
        holder["missing"].clear()
        screen.refresh_permissions()
        await pilot.pause()
        assert not box.display and screen._timer is None


async def test_onboarding_defers_engine_start_and_permission_poll_until_done():
    app, _, holder, _ = onboarding_app(key="sk-or-v1-existing-abcd", missing=[PERMISSIONS["accessibility"]])
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.pause()
        assert isinstance(app.screen, OnboardingScreen)
        assert not holder["engine"].started
        assert app._permission_timer is None
        assert holder["devices_changed"] is None
        await pilot.click("#start")
        await pilot.pause()
        assert holder["engine"].started
        assert app._permission_timer is not None
        assert holder["devices_changed"] is not None


async def test_onboarding_mic_test_runs_on_audio_thread_and_cleans_up():
    import threading
    from textual.widgets import Button

    ui_tid = threading.get_ident()

    class FakeMic:
        def __init__(self):
            self.device = None
            self.recording = False
            self.level = 0.0
            self.peak = 0
            self.peaks = iter([5000, 0, 5000])
            self.start_threads = []
            self.stop_threads = []
            self.stop_event = threading.Event()

        def start(self):
            self.start_threads.append(threading.current_thread())
            self.recording = True
            self.peak = next(self.peaks)
            self.level = 0.25 if self.peak else 0.0

        def stop(self):
            self.stop_threads.append(threading.current_thread())
            self.recording = False
            self.stop_event.set()
            return b"", 0.5

    mic = FakeMic()
    app, _, _, _ = onboarding_app(key="sk-or-v1-existing-abcd")
    app._onboarding_kwargs["test_recorder"] = lambda: mic
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.pause()
        screen = app.screen
        screen.query_one("#test-mic", Button).active_effect_duration = 0
        await pilot.click("#test-mic")
        await pilot.pause(0.1)
        assert len(mic.start_threads) == 1 and mic.start_threads[0].ident != ui_tid
        assert mic.start_threads[0].name == "whisperer-audio"
        assert str(screen.query_one("#test-mic").label) == "Stop test"
        assert "speak now" in label(screen, "#mic-meter")
        await pilot.click("#test-mic")
        await pilot.pause(0.1)
        assert len(mic.stop_threads) == 1 and mic.stop_threads[0].ident != ui_tid
        assert "Mic heard audio" in label(screen, "#mic-meter")
        # Silent mic warns:
        await pilot.click("#test-mic")
        await pilot.pause(0.1)
        await pilot.click("#test-mic")
        await pilot.pause(0.1)
        assert "No audio heard" in label(screen, "#mic-meter")
        # Unmounting stops any active mic test cleanly on the audio thread without crashing:
        mic.stop_event.clear()
        await pilot.click("#test-mic")
        await pilot.pause(0.1)
        assert mic.recording
    assert mic.stop_event.wait(2) and not mic.recording


async def test_onboarding_mic_test_hang_uses_deadline_without_freezing_ui(monkeypatch):
    import threading
    import time
    from textual.widgets import Button

    from whisperer import engine

    monkeypatch.setattr(engine, "START_DEADLINE", 0.25)

    class HungStartMic:
        device = None
        recording = False
        level = 0.0
        peak = 0

        def __init__(self):
            self.entered = threading.Event()
            self.release = threading.Event()
            self.abandoned = False

        def start(self):
            self.entered.set()
            self.release.wait(5)

        def stop(self):
            return b"", 0.0

        def abandon(self):
            self.abandoned = True

    mic = HungStartMic()
    app, _, _, _ = onboarding_app(key="sk-or-v1-existing-abcd")
    app._onboarding_kwargs["test_recorder"] = lambda: mic
    try:
        async with app.run_test(size=(110, 44)) as pilot:
            await pilot.pause()
            screen = app.screen
            screen.query_one("#test-mic", Button).active_effect_duration = 0
            t0 = time.monotonic()
            await pilot.click("#test-mic")
            assert time.monotonic() - t0 < 1.0  # UI click returned without waiting for the 5s CoreAudio hang
            assert mic.entered.wait(1)
            await pilot.pause(0.35)
            assert mic.abandoned
            assert "stopped responding" in label(screen, "#mic-meter")
            assert str(screen.query_one("#test-mic").label) == "Test mic"
    finally:
        mic.release.set()
