"""Compare STT models on your own recordings: latency, word error rate, cost."""

from __future__ import annotations

import re
import statistics
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

from .openrouter import DEFAULT_DATA_POLICY, EVENT_TAG, TranscriptionError, transcribe_full

RETRIES = 3
AUDIO_EXTS ={".wav", ".mp3", ".m4a", ".flac", ".ogg", ".webm", ".aac"}


@dataclass
class Run:
    file: Path
    model: str
    keyterms: bool
    seconds: float
    text: str = ""
    error: str = ""
    wer: float | None = None
    cost: float | None = None
    keyterms_rejected: bool = False
    audio: str = ""  # upload variant, e.g. "flac+trim"; "" = the file as it is
    upload_kb: float | None = None

    @property
    def label(self) -> str:
        label = self.model + (f" [{self.audio}]" if self.audio else "")
        if not self.keyterms:
            return label
        return label + (" +kt(rejected)" if self.keyterms_rejected else " +kt")


def words(text: str) -> list[str]:
    """Lowercased words, ignoring punctuation and [sound-event] tags."""
    return re.findall(r"\w+(?:'\w+)*", EVENT_TAG.sub(" ", text).lower())


def wer(reference: str, hypothesis: str) -> float:
    """Word error rate: word-level edit distance / reference length."""
    ref, hyp = words(reference), words(hypothesis)
    if not ref:
        return 0.0 if not hyp else 1.0
    prev = list(range(len(hyp) + 1))
    for i, r in enumerate(ref, 1):
        cur = [i] + [0] * len(hyp)
        for j, h in enumerate(hyp, 1):
            cur[j] = min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (r != h))
        prev = cur
    return prev[-1] / len(ref)


def collect_files(paths: list[Path]) -> list[Path]:
    out: list[Path] = []
    for p in paths:
        if p.is_dir():
            out += sorted(f for f in p.iterdir() if f.suffix.lower() in AUDIO_EXTS)
        elif p.exists():
            out.append(p)
    return out


def run_bench(
    files: list[Path],
    models: list[str],
    *,
    language: str | None,
    keyterms: list[str],
    prompt: str | None,
    keyterms_ab: bool,
    data_policy: str = DEFAULT_DATA_POLICY,
    workers: int = 2,
    audio_variants: list[tuple[str, bool]] | None = None,
) -> list[Run]:
    """audio_variants: (format, trim) pairs to upload WAV clips as; None = as they are."""
    hinted = bool(keyterms or prompt)
    shapes = audio_variants or [("wav", False)]
    variants = [(m, k, a) for m in models for k in ((False, True) if keyterms_ab and hinted else (hinted,))
                for a in shapes]

    def job(file: Path, model: str, use_hints: bool, shape: tuple[str, bool]) -> Run:
        audio = file.read_bytes()
        audio_format = file.suffix.lstrip(".").lower()
        name = ""
        if audio_format == "wav" and (audio_variants and len(shapes) > 1 or shape != ("wav", False)):
            from .audio import prepare
            audio, audio_format, _ = prepare(audio, shape[0], shape[1])
            name = shape[0] + ("+trim" if shape[1] else "")
        elapsed = 0.0  # request time over all attempts (our own backoff sleeps excluded)
        for attempt in range(RETRIES + 1):
            t0 = time.perf_counter()
            try:
                res = transcribe_full(
                    audio,
                    model=model,
                    audio_format=audio_format,
                    language=language,
                    keyterms=keyterms if use_hints else None,
                    prompt=prompt if use_hints else None,
                    data_policy=data_policy,
                )
                elapsed += time.perf_counter() - t0
                break
            except TranscriptionError as e:
                elapsed += time.perf_counter() - t0
                # 402 = credit reservation for in-flight requests, 429 = rate limit
                if e.status in (402, 429) and attempt < RETRIES:
                    time.sleep(2 * 2**attempt)
                    continue
                return Run(file, model, use_hints, elapsed, error=str(e), audio=name,
                           upload_kb=len(audio) / 1024)
        run = Run(file, model, use_hints, elapsed, res.text,
                  cost=res.cost, keyterms_rejected=res.keyterms_dropped, audio=name, upload_kb=len(audio) / 1024)
        ref = file.with_suffix(".txt")
        if ref.exists():
            run.wer = wer(ref.read_text(), res.text)
        return run

    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [pool.submit(job, f, m, k, a) for f in files for m, k, a in variants]
        return [f.result() for f in futures]


def report(runs: list[Run]) -> str:
    lines: list[str] = []
    for file in dict.fromkeys(r.file for r in runs):
        lines.append(f"\n## {file.name}")
        ref = file.with_suffix(".txt")
        if ref.exists():
            lines.append(f"   reference: {ref.read_text().strip()}")
        for r in (r for r in runs if r.file == file):
            stats = f"{r.seconds:5.2f}s"
            if r.wer is not None:
                stats += f"  WER {r.wer:6.1%}"
            lines.append(f"   {r.label:<44} {stats}")
            lines.append(f"      {'ERROR: ' + r.error if r.error else r.text}")

    lines.append("\n## Summary")
    header = f"   {'model':<44} {'ok':>5} {'median s':>9} {'mean WER':>9} {'cost $':>10} {'upload KB':>10}"
    lines.append(header)
    lines.append("   " + "-" * (len(header) - 3))
    labels = list(dict.fromkeys(r.label.replace(" +kt(rejected)", " +kt") for r in runs))
    for label in labels:
        group = [r for r in runs if r.label.replace(" +kt(rejected)", " +kt") == label]
        ok = [r for r in group if not r.error]
        med = f"{statistics.median(r.seconds for r in ok):.2f}" if ok else "-"
        wers = [r.wer for r in ok if r.wer is not None]
        mw = f"{statistics.mean(wers):.1%}" if wers else "-"
        costs = [r.cost for r in ok if r.cost is not None]
        cost = f"{sum(costs):.5f}" if costs else "-"
        kb = [r.upload_kb for r in group if r.upload_kb is not None]
        size = f"{sum(kb):.0f}" if kb else "-"
        lines.append(f"   {label:<44} {len(ok):>2}/{len(group):<2} {med:>9} {mw:>9} {cost:>10} {size:>10}")
    if any(r.keyterms_rejected for r in runs):
        lines.append("\n   +kt(rejected): provider refused keyterms/prompt, result is without them.")
    if not any(r.wer is not None for r in runs):
        lines.append("\n   No WER: add a reference transcript next to each clip (clip.wav -> clip.txt).")
    return "\n".join(lines)
