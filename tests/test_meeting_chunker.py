import sys
import threading

import numpy as np

from whisperer.meeting.chunker import Chunker


def _tone(n, amp=0.5):
    return (amp * np.sin(np.linspace(0, 200, n))).astype(np.float32)


def test_cuts_on_silence_after_min():
    got = []
    c = Chunker(got.append, min_s=1.0, max_s=10.0, silence_s=0.5)
    c.feed("system", _tone(16000), 0.0)  # 1.0 s speech
    c.feed("system", np.zeros(16000, np.float32), 1.0)  # 1.0 s silence -> cut
    assert len(got) == 1 and got[0].index == 1 and got[0].offset_s == 0.0


def test_hard_cap_without_silence():
    got = []
    c = Chunker(got.append, min_s=0.5, max_s=2.0)
    for i in range(6):
        c.feed("system", _tone(16000), float(i))
    assert [round(ch.duration_s, 2) for ch in got] == [2.0, 2.0, 2.0]
    assert [ch.index for ch in got] == [1, 2, 3]
    assert [ch.offset_s for ch in got] == [0.0, 2.0, 4.0]


def test_hard_cap_never_exceeded_with_odd_buffers():
    got = []
    c = Chunker(got.append, min_s=0.5, max_s=1.0)
    for i in range(40):
        c.feed("system", _tone(777), i * 777 / 16000)
    c.flush()
    assert got and all(ch.duration_s <= 1.0 + 1e-9 for ch in got)
    assert sum(len(ch.samples) for ch in got) == 40 * 777


def test_mixes_channels_and_flush():
    got = []
    c = Chunker(got.append, min_s=100, max_s=100)
    c.feed("system", np.full(8000, 0.4, np.float32), 0.0)
    c.feed("mic", np.full(8000, 0.4, np.float32), 0.0)
    c.flush()
    assert len(got) == 1 and np.allclose(got[0].samples, 0.4 + 0.4 * 0.7, atol=1e-3)


def test_mix_is_clipped():
    got = []
    c = Chunker(got.append, min_s=100, max_s=100)
    c.feed("system", np.full(1600, 0.9, np.float32), 0.0)
    c.feed("mic", np.full(1600, 0.9, np.float32), 0.0)
    c.flush()
    assert got[0].samples.max() == 1.0


def test_silent_chunk_not_cut_before_min():
    got = []
    c = Chunker(got.append, min_s=2.0, max_s=10.0, silence_s=0.5)
    c.feed("system", np.zeros(16000, np.float32), 0.0)
    assert got == []


def test_interleaved_channels_align_by_pts():
    got = []
    c = Chunker(got.append, min_s=100, max_s=100)
    # mic runs ahead in delivery order; system buffers arrive later
    c.feed("mic", np.full(1600, 0.2, np.float32), 0.0)
    c.feed("mic", np.full(1600, 0.2, np.float32), 0.1)
    c.feed("system", np.full(1600, 0.5, np.float32), 0.0)
    c.feed("system", np.full(1600, 0.5, np.float32), 0.1)
    c.flush()
    s = got[0].samples
    assert len(s) == 3200
    assert np.allclose(s, 0.5 + 0.2 * 0.7, atol=1e-3)


def test_gap_in_one_channel_is_zero_filled():
    got = []
    c = Chunker(got.append, min_s=100, max_s=100)
    c.feed("system", np.full(1600, 0.5, np.float32), 0.0)
    c.feed("system", np.full(1600, 0.5, np.float32), 0.2)  # 0.1 s missing
    c.flush()
    s = got[0].samples
    assert len(s) == 4800
    assert np.allclose(s[1600:3200], 0.0) and np.allclose(s[3200:], 0.5)


def test_non_zero_first_pts_is_meeting_clock_origin():
    got = []
    c = Chunker(got.append, min_s=1.0, max_s=1.0)
    c.feed("system", _tone(16000), 12.5)
    c.feed("system", _tone(16000), 13.5)
    c.flush()
    assert [ch.offset_s for ch in got] == [0.0, 1.0]


def test_empty_buffer_ignored_and_flush_empty_emits_nothing():
    got = []
    c = Chunker(got.append)
    c.feed("system", np.zeros(0, np.float32), 3.0)
    c.flush()
    assert got == []


def test_late_burst_after_chunk_emitted_is_counted():
    got = []
    c = Chunker(got.append, min_s=1.0, max_s=1.0)
    c.feed("system", np.full(16000 * 5, 0.3, np.float32), 0.0)  # mic silent: skew rule releases 3 s
    assert got and c.skew_dropped == 0
    c.feed("mic", np.full(16000, 0.3, np.float32), 0.0)  # arrives for a long-emitted chunk
    assert c.skew_dropped > 0


def test_pts_jitter_is_snapped():
    got = []
    c = Chunker(got.append, min_s=100, max_s=100)
    c.feed("system", np.full(1600, 0.5, np.float32), 0.0)
    c.feed("system", np.full(1600, 0.5, np.float32), 0.1 + 0.001)  # 1 ms late: no inserted zeros
    c.feed("system", np.full(1600, 0.5, np.float32), 0.2 + 0.0005 - 0.002)  # ~1.5 ms early: no trim
    c.flush()
    s = got[0].samples
    assert len(s) == 4800 and np.all(s == 0.5)


def test_snapshot_is_the_open_chunk():
    got = []
    c = Chunker(got.append, min_s=2.0, max_s=2.0)
    assert c.snapshot() is None
    c.feed("system", _tone(16000 * 3), 0.0)
    s = c.snapshot()
    assert (s.index, s.offset_s, s.duration_s) == (2, 2.0, 1.0)
    c.flush()
    assert got[1].index == 2 and np.array_equal(got[1].samples, s.samples)


def test_channels_fed_from_two_threads():
    got, errors = [], []
    c = Chunker(got.append, min_s=5.0, max_s=5.0)

    def run(channel, size):
        try:
            for i in range(0, 16000 * 20, size):
                c.feed(channel, np.full(size, 0.1, np.float32), i / 16000)
                c.snapshot()
        except Exception as e:
            errors.append(e)

    interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-6)
    try:
        threads = [threading.Thread(target=run, args=a) for a in (("mic", 512), ("system", 320))]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
    finally:
        sys.setswitchinterval(interval)
    c.flush()
    assert not errors
    assert [ch.index for ch in got] == [1, 2, 3, 4] and sum(len(ch.samples) for ch in got) == 16000 * 20


def test_chunk_carries_both_channels_levels():
    got = []
    c = Chunker(got.append, min_s=2.0, max_s=2.0)
    for i, mic in enumerate((0.0, 0.1, 0.1)):
        c.feed("system", np.full(16000, 0.5, np.float32), float(i))
        c.feed("mic", np.full(16000, mic, np.float32), float(i))
    c.flush()
    first, second = got
    assert first.levels["mic"].tolist() == [-127] * 10 + [-20] * 10  # before the mix and its gains
    assert first.levels["system"].tolist() == [-6] * 20
    assert second.levels["mic"].tolist() == [-20] * 10 and len(second.levels["system"]) == 10


def test_levels_of_a_channel_that_never_delivered():
    got = []
    c = Chunker(got.append, min_s=1.0, max_s=1.0)
    c.feed("system", np.full(16000, 0.5, np.float32), 0.0)
    c.flush()
    assert got[0].levels["mic"].tolist() == [-127] * 10


def test_pause_is_found_in_a_noisy_room():
    rng = np.random.default_rng(0)
    noise = lambda s: rng.normal(0, 10 ** (-42 / 20), int(s * 16000)).astype(np.float32)  # noqa: E731
    speech = lambda s: noise(s) + _tone(int(s * 16000), 0.2)  # noqa: E731
    got = []
    c = Chunker(got.append, min_s=10.0, max_s=60.0)
    t = 0.0
    for part in (speech(6), noise(1.5), speech(6), noise(1.5), speech(6)):
        for i in range(0, len(part), 1600):
            c.feed("system", part[i:i + 1600], t)
            t += len(part[i:i + 1600]) / 16000
    assert [ch.index for ch in got] == [1] and 13.5 < got[0].duration_s < 15.0  # in the second pause


def test_steady_speech_is_not_taken_for_background():
    got = []
    c = Chunker(got.append, min_s=2.0, max_s=60.0)
    for i in range(20):
        c.feed("system", _tone(16000, 0.2), float(i))
    assert got == []
