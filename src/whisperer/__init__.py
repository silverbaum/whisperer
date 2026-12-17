"""whisperer: local transcription wrapper around OpenRouter STT models."""

from importlib.metadata import PackageNotFoundError, version

try:
    __version__ = version("whisperer")
except PackageNotFoundError:  # running from a plain source tree
    __version__ = "0.0.0+source"

DEFAULT_MODEL = "microsoft/mai-transcribe-2.5"
# Pre-fills `whisperer record` references; deliberately not the dictation default.
# Must have a zero-data-retention endpoint, or `record` fails under the default `data_policy`.
DRAFT_MODEL = "elevenlabs/scribe-v2"

# Built-in `bench_models` list; each model has a zero-data-retention endpoint.
# `whisperer models --all` lists every transcription model OpenRouter offers.
BENCH_MODELS = [
    "microsoft/mai-transcribe-2.5",
    "elevenlabs/scribe-v2",
    "nvidia/parakeet-tdt-0.6b-v3",
    "openai/whisper-large-v3-turbo",
    "assemblyai/universal-3-6-pro",
]
