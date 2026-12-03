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
