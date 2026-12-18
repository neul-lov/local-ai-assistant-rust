"""Model engine worker for the Local AI Assistant core.

Runs in its own process (``python -m lai_engines.worker --event-fd N``), started by the Rust core's
``SubprocessEngineHost``. Self-contained: it does not import ``lai_core``.
"""
