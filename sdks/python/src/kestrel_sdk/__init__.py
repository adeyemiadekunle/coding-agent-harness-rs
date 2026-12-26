"""Official Python SDK for Kestrel — universal Rust coding agent harness."""

from .client import (
    AsyncKestrelClient,
    CodeExecResult,
    KestrelClient,
    KestrelHttpClient,
    KestrelRpcError,
    PromptResult,
    Question,
)

__version__ = "0.10.0"
__all__ = [
    "KestrelClient",
    "AsyncKestrelClient",
    "KestrelHttpClient",
    "KestrelRpcError",
    "PromptResult",
    "Question",
    "CodeExecResult",
    "__version__",
]
