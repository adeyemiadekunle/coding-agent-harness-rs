"""Official Python SDK for Kestrel — universal Rust coding agent harness."""

from .client import (
    AsyncKestrelClient,
    CodeExecResult,
    KestrelClient,
    KestrelHttpClient,
    KestrelRpcError,
    PromptResult,
)

__version__ = "0.7.0"
__all__ = [
    "KestrelClient",
    "AsyncKestrelClient",
    "KestrelHttpClient",
    "KestrelRpcError",
    "PromptResult",
    "CodeExecResult",
    "__version__",
]
