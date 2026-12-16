"""Small fixes & native CoreAudio/AudioQueue recorder/device coverage."""

import argparse
import ctypes
import io
import wave

import numpy as np
import pytest

from whisperer import cli, config, devices, recorder
from whisperer.indicator import StatusLine


def test_failed_stream_start_does_not_leave_recorder_recording(monkeypatch):
    closed = []

    class BrokenStream:
        def start(self):
            raise recorder.AudioError("device busy")

        def close(self):
            closed.append(True)

    monkeypatch.setattr(recorder, "_open_stream", lambda rate, uid, cb: BrokenStream())
    r = recorder.Recorder()
    with pytest.raises(recorder.AudioError):
        r.start()
    assert r.recording is False and closed == [True]


def test_status_thread_stops_when_cleared():
    s = StatusLine(stream=io.StringIO())
    s.enabled = True
    s.spinner("transcribing")
    t = s._thread
    assert t is not None and t.is_alive()
    s.clear()
    t.join(1)
    assert not t.is_alive() and s._thread is None


def test_second_instance_is_refused():
    first = cli.single_instance_lock()
    assert first is not None
    try:
        assert cli.single_instance_lock() is None
    finally:
        first.close()
    again = cli.single_instance_lock()
    assert again is not None
    again.close()


def test_devices_set_uses_the_listed_number(monkeypatch):
    listed = [devices.InputDevice(3, "MacBook Air Microphone", 1, True),
              devices.InputDevice(7, "USB Mic", 1, False)]
    monkeypatch.setattr(devices, "list_inputs", lambda refresh=False: listed)
    cli.cmd_devices(argparse.Namespace(action="set", name="2"))
    assert config.resolve("device")[0] == "USB Mic"


def test_stop_that_raises_does_not_leave_recorder_recording():
    closed = []

    class Stream:
        def stop(self):
            raise recorder.AudioError("device gone")

        def close(self):
            closed.append(True)

    r = recorder.Recorder()
    r._stream = Stream()
    with pytest.raises(recorder.AudioError):
        r.stop()
    assert not r.recording and closed == [True]


def test_abandon_pins_stream_without_touching_it(monkeypatch):
    abandoned = []
    monkeypatch.setattr(recorder, "_ABANDONED", abandoned)
    touched = []

    class StuckStream:
        def stop(self):
            touched.append("stop")

        def close(self):
            touched.append("close")

    r = recorder.Recorder()
    s = StuckStream()
    r._stream = s
    r.abandon()
    assert not r.recording and touched == [] and abandoned == [s]


def test_recorder_collects_pcm_chunks_into_16khz_wav(monkeypatch):
    captured = {}

    class FakeStream:
        def __init__(self, rate, uid, cb):
            captured["rate"] = rate
            captured["uid"] = uid
            self.cb = cb
            self.stopped = False
            self.closed = False

        def start(self):
            # Feed 0.1 s (1600 samples) of a 440 Hz tone in two chunks.
            t = np.arange(1600) / 16_000
            pcm = (np.sin(2 * np.pi * 440 * t) * 10_000).astype("<i2").tobytes()
            self.cb(pcm[:1600])
            self.cb(pcm[1600:])

        def stop(self):
            self.stopped = True

        def close(self):
            self.closed = True

    monkeypatch.setattr(recorder, "_open_stream", FakeStream)
    monkeypatch.setattr(recorder, "device_uid", lambda dev_id: f"uid-{dev_id}")
    r = recorder.Recorder(device=42)
    r.start()
    assert r.recording and captured == {"rate": 16_000, "uid": "uid-42"}
    assert r.peak > 9_000 and r.level > 0.1
    wav_bytes, seconds = r.stop()
    assert not r.recording and seconds == pytest.approx(0.1)
    with wave.open(io.BytesIO(wav_bytes)) as w:
        assert (w.getnchannels(), w.getsampwidth(), w.getframerate(), w.getnframes()) == (1, 2, 16_000, 1600)


def test_recorder_raises_when_device_id_vanished(monkeypatch):
    monkeypatch.setattr(recorder, "device_uid", lambda dev_id: None)
    r = recorder.Recorder(device=99)
    with pytest.raises(recorder.AudioError, match="no longer available"):
        r.start()
    assert not r.recording


def test_coreaudio_and_audioqueue_struct_layouts_match_macos_abi():
    # Verified against macOS SDK headers via clang (64-bit arm64 / x86_64).
    addr = devices.AudioObjectPropertyAddress
    assert ctypes.sizeof(addr) == 12
    assert (addr.mSelector.offset, addr.mScope.offset, addr.mElement.offset) == (0, 4, 8)

    asbd = recorder.AudioStreamBasicDescription
    assert ctypes.sizeof(asbd) == 40
    assert (
        asbd.mSampleRate.offset, asbd.mFormatID.offset, asbd.mFormatFlags.offset,
        asbd.mBytesPerPacket.offset, asbd.mFramesPerPacket.offset, asbd.mBytesPerFrame.offset,
        asbd.mChannelsPerFrame.offset, asbd.mBitsPerChannel.offset, asbd.mReserved.offset,
    ) == (0, 8, 12, 16, 20, 24, 28, 32, 36)

    buf = recorder.AudioQueueBuffer
    assert ctypes.sizeof(buf) == 56
    assert (
        buf.mAudioDataBytesCapacity.offset, buf.mAudioData.offset,
        buf.mAudioDataByteSize.offset, buf.mUserData.offset,
        buf.mPacketDescriptionCapacity.offset, buf.mPacketDescriptions.offset,
        buf.mPacketDescriptionCount.offset,
    ) == (0, 8, 16, 24, 32, 40, 48)


def test_format_osstatus_decodes_printable_fourcc():
    assert recorder.format_osstatus(devices.fourcc("!dev")) == "OSStatus 560227702 ('!dev')"
    assert recorder.format_osstatus(-50) == "OSStatus -50"


def test_device_match_supports_id_uid_exact_and_substring():
    devs = [
        devices.InputDevice(64, "MacBook Air Microphone", 1, True, "BuiltInMicrophoneDevice"),
        devices.InputDevice(78, "Topias’s AirPods Pro", 1, False, "AA-BB-CC:input"),
    ]
    assert devices._match("78", devs) is devs[1]
    assert devices._match("builtinmicrophonedevice", devs) is devs[0]
    assert devices._match("MacBook Air Microphone", devs) is devs[0]
    assert devices._match("airpods", devs) is devs[1]
    assert devices._match("nonexistent", devs) is None


def test_device_watcher_registers_fires_and_unregisters(monkeypatch):
    added, removed, set_props = [], [], []

    class FakeCA:
        def AudioObjectSetPropertyData(self, obj, addr_ptr, _qs, _qd, size, data_ptr):
            addr = addr_ptr._obj
            set_props.append((obj, addr.mSelector, size, ctypes.cast(data_ptr, ctypes.POINTER(ctypes.c_void_p)).contents.value))
            return 0

        def AudioObjectAddPropertyListener(self, obj, addr_ptr, cb, _ctx):
            addr = addr_ptr._obj
            added.append((obj, addr.mSelector, cb))
            return 0

        def AudioObjectRemovePropertyListener(self, obj, addr_ptr, cb, _ctx):
            addr = addr_ptr._obj
            removed.append((obj, addr.mSelector, cb))
            return 0

    monkeypatch.setattr(devices, "IS_MAC", True)
    monkeypatch.setattr(devices, "_coreaudio", lambda: FakeCA())

    hits = []
    fail = False

    def on_change():
        if fail:
            raise RuntimeError("boom")
        hits.append(1)

    w = devices.watch_inputs(on_change)
    assert w.active
    assert set_props == [(devices._SYSTEM_OBJECT, devices._PROP_RUN_LOOP, ctypes.sizeof(ctypes.c_void_p), None)]
    assert [sel for _, sel, _ in added] == [devices._PROP_DEVICES, devices._PROP_DEFAULT_IN]

    # Trigger registered C callback; exceptions from on_change are swallowed so C never crashes.
    cb = added[0][2]
    assert cb(devices._SYSTEM_OBJECT, 1, None, None) == 0
    assert hits == [1]
    fail = True
    assert cb(devices._SYSTEM_OBJECT, 1, None, None) == 0
    assert hits == [1]
    fail = False

    # Stop unregisters both properties, is idempotent, and suppresses further callbacks.
    w.stop()
    w.stop()
    assert not w.active
    assert [sel for _, sel, _ in removed] == [devices._PROP_DEVICES, devices._PROP_DEFAULT_IN]
    assert cb(devices._SYSTEM_OBJECT, 1, None, None) == 0
    assert hits == [1]


def test_device_watcher_noop_off_macos(monkeypatch):
    monkeypatch.setattr(devices, "IS_MAC", False)
    w = devices.watch_inputs(lambda: None)
    assert not w.active
    w.stop()
