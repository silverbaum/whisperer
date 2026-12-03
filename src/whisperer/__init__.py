"""whisperer: local transcription wrapper around OpenRouter STT models."""

DEFAULT_MODEL = "microsoft/mai-transcribe-2"
# Pre-fills `whisperer record` references; deliberately not the dictation default.
DRAFT_MODEL = "microsoft/azure-llm-speech"

# Built-in fallback for the `bench_models` config key.
# `whisperer models --all` lists every transcription model OpenRouter offers.
BENCH_MODELS = [
    "microsoft/azure-llm-speech",
    "microsoft/mai-transcribe-2",
    "elevenlabs/scribe-v2",
    "x-ai/grok-stt-2.0",
    "openai/gpt-transcribe",
    "assemblyai/universal-3-6-pro",
]
