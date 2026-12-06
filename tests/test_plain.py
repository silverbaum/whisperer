"""Plain log front end: what gets printed for each engine event."""

from whisperer.engine import Dictation, Notice, Phase, PhaseChanged, RecordingStopped
from whisperer.plain import PlainUI


def d(**kw):
    base = dict(raw="um hi", text="Hi.", seconds=1.0, model="stt", cleanup_model="chat",
                stt_cost=0.001, cleanup_cost=0.0002, inserted=True)
    return Dictation(**{**base, **kw})


def run(events, capsys):
    ui = PlainUI()
    for e in events:
        ui.handle(e)
    ui.close()
    return capsys.readouterr().err  # not a TTY under pytest: plain lines, no animation


def test_dictation_with_cleanup(capsys):
    err = run([d()], capsys)
    assert "raw: um hi" in err and "→ Hi." in err
    assert "cost $0.00120 (transcription $0.00100 + cleanup $0.00020), session $0.0012" in err


def test_dictation_without_cleanup_has_simple_cost(capsys):
    err = run([d(text="um hi", cleanup_model=None, cleanup_cost=None)], capsys)
    assert "raw:" not in err and "cost $0.00100, session" in err


def test_unknown_cost_and_session_total(capsys):
    err = run([d(stt_cost=None, cleanup_cost=None), d()], capsys)
    assert "cost n/a" in err and "session $0.0012" in err


def test_phases_and_notices_without_tty(capsys):
    err = run([RecordingStopped(0.1, False), PhaseChanged(Phase.TRANSCRIBING, "stt"),
               Notice("cleanup timed out; using raw transcript", "warn")], capsys)
    assert "too short (0.10s), ignored" in err
    assert "transcribing with stt…" in err
    assert "cleanup timed out" in err


def test_text_that_was_not_pasted_says_so(capsys):
    out = run([d(inserted=False)], capsys)
    assert "NOT INSERTED: Hi." in out


def test_cost_line_includes_timing(capsys):
    out = run([d(total_s=1.42, stt_s=0.91, cleanup_s=0.38, insert_s=0.13)], capsys)
    assert "took 1.42 s (transcribe 0.91 · cleanup 0.38 · paste 0.13)" in out
