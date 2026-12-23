import numpy as np


def test_to_float32_int16_mono():
    from whisperer.meeting.capture import to_float32
    raw = np.array([0, 16384, -32768], dtype=np.int16).tobytes()
    out = to_float32(raw, is_float=False)
    assert out.dtype == np.float32 and np.allclose(out, [0.0, 0.5, -1.0])


def test_to_float32_float32_stereo_averages():
    from whisperer.meeting.capture import to_float32
    raw = np.array([1.0, 0.0, -0.5, -0.5], dtype=np.float32).tobytes()
    assert np.allclose(to_float32(raw, is_float=True, channels=2), [0.5, -0.5])


def test_available_false_off_darwin(monkeypatch):
    from whisperer.meeting import capture
    monkeypatch.setattr(capture.sys, "platform", "linux")
    assert capture.available() is False


def test_available_checks_version(monkeypatch):
    from whisperer.meeting import capture
    monkeypatch.setattr(capture.sys, "platform", "darwin")
    monkeypatch.setattr(capture.platform, "mac_ver", lambda: ("14.6", ("", "", ""), ""))
    assert capture.available() is False
    monkeypatch.setattr(capture.platform, "mac_ver", lambda: ("15.2", ("", "", ""), ""))
    assert capture.available() is True


def test_resample_48k_to_16k_decimates():
    from whisperer.meeting.capture import resample
    out, carry = resample(np.arange(48, dtype=np.float32), 48000.0)
    assert out.dtype == np.float32 and len(out) == 16 and len(carry) == 0
    assert np.allclose(out[:2], [1.0, 4.0])


def test_resample_carries_remainder_across_buffers():
    from whisperer.meeting.capture import resample
    x = np.arange(170 * 30, dtype=np.float32)
    whole, _ = resample(x, 48000.0)
    parts, carry = [], None
    for i in range(0, len(x), 170):  # 170 % 3 == 2: remainders every buffer
        out, carry = resample(x[i:i + 170], 48000.0, carry)
        parts.append(out)
    joined = np.concatenate(parts)
    assert len(joined) + len(carry) // 3 == len(x) // 3
    assert np.allclose(joined, whole[: len(joined)])  # continuous across boundaries


def test_resample_16k_unchanged_and_odd_rate_length():
    from whisperer.meeting.capture import resample
    x = np.zeros(160, dtype=np.float32)
    assert resample(x, 16000.0)[0] is x
    assert len(resample(np.zeros(441, dtype=np.float32), 44100.0)[0]) == 160


def test_to_float32_planar_stereo():
    from whisperer.meeting.capture import to_float32
    raw = np.array([1.0, 1.0, 0.0, 0.0], dtype=np.float32).tobytes()  # L,L,R,R
    assert np.allclose(to_float32(raw, is_float=True, channels=2, interleaved=False), [0.5, 0.5])


def test_available_accepts_bare_major(monkeypatch):
    from whisperer.meeting import capture
    monkeypatch.setattr(capture.sys, "platform", "darwin")
    monkeypatch.setattr(capture.platform, "mac_ver", lambda: ("15", ("", "", ""), ""))
    assert capture.available() is True
    monkeypatch.setattr(capture.platform, "mac_ver", lambda: ("14", ("", "", ""), ""))
    assert capture.available() is False


def test_resampler_same_rate_carry_kept_rate_change_discards_it():
    from whisperer.meeting.capture import Resampler
    r = Resampler()
    r.process(np.arange(170, dtype=np.float32), 48000.0)  # 170 % 3 == 2 samples carried
    assert len(r.carry) == 2
    out = r.process(np.arange(4, dtype=np.float32), 48000.0)  # same rate: carry is used
    assert len(r.carry) == 0 and len(out) == 2
    r.process(np.arange(170, dtype=np.float32), 48000.0)
    assert len(r.carry) == 2
    out = r.process(np.arange(160, dtype=np.float32), 16000.0)  # rate changed: stale carry discarded
    assert len(out) == 160 and len(r.carry) == 0 and r.discarded == 2
    assert r.process(np.arange(6, dtype=np.float32), 48000.0).tolist() == [1.0, 4.0]  # fresh state


def test_resampler_44k_is_continuous_across_buffers():
    from whisperer.meeting.capture import Resampler
    x = np.sin(np.arange(44100 * 2) * 0.01).astype(np.float32)
    whole = Resampler().process(x, 44100.0)
    r, parts = Resampler(), []
    for i in range(0, len(x), 1000):  # 1000 samples: not a multiple of the 2.756 ratio
        parts.append(r.process(x[i:i + 1000], 44100.0))
    joined = np.concatenate(parts)
    assert abs(len(joined) - len(whole)) <= 1 and len(joined) in range(31999 - 1, 32001)
    n = min(len(joined), len(whole))
    assert np.allclose(joined[:n], whole[:n], atol=1e-5)


def test_microphone_is_selected_by_uid():
    from whisperer.meeting import capture

    class Config:
        uid = None

        def setMicrophoneCaptureDeviceID_(self, uid):
            self.uid = uid

    for uid in ("uid-1", None):  # None: the system default, which is what SCK does by itself
        cfg = Config()
        capture.select_microphone(cfg, uid)
        assert cfg.uid == uid
