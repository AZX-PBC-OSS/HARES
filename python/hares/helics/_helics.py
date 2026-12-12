"""Shared optional import of the external ``helics`` wheel.

Every ``hares.helics`` module that uses the wheel binds ``helics`` from here,
so the missing-wheel error (message and cause) is defined in exactly one place.
The failing import is captured as ``_exc``: a private binding keeps it out of
the package's exported surface (``pyright --verifytypes``).
"""

try:
    import helics
except ImportError as _exc:  # pragma: no cover - exercised via import test
    raise ImportError(
        "HELICS not installed. Install with: pip install 'hares[helics]'"
    ) from _exc

__all__ = ["helics"]
