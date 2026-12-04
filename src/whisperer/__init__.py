"""whisperer: local transcription wrapper around OpenRouter STT models."""

from importlib.metadata import PackageNotFoundError, version

try:
    __version__ = version("whisperer")
except PackageNotFoundError:  # running from a plain source tree
    __version__ = "0.0.0+source"

DEFAULT_MODEL = "microsoft/mai-transcribe-2.5"
# Pre-fills `whisperer record` references; deliberately not the dictation default.
DRAFT_MODEL = "microsoft/azure-llm-speech"

# Built-in fallback for the `bench_models` config key.
# `whisperer models --all` lists every transcription model OpenRouter offers.
BENCH_MODELS = [
    "microsoft/azure-llm-speech",
    "microsoft/mai-transcribe-2.5",
    "elevenlabs/scribe-v2",
    "openai/whisper-large-v3",
    "x-ai/grok-stt-2.0",
    "openai/gpt-transcribe",
    "assemblyai/universal-3-6-pro",
]
