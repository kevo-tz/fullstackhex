"""Tests for the FastAPI lifespan and startup initialization.

Covers:
- lifespan context manager calls setup_logging without error
- _register_metrics creates module-level counters at import
- _register_metrics is idempotent (second call is a no-op)
- Settings behavior with environment variable
- Health endpoint metadata
"""

import logging
import os
import subprocess
import sys
from importlib.metadata import version

from app.main import app, lifespan, register_metrics

PY_API_VERSION = version("py-api")


def test_register_metrics_creates_counters() -> None:
    """Calling register_metrics explicitly creates module-level counters."""
    register_metrics()
    from app.main import PYTHON_REQUEST_DURATION, PYTHON_REQUESTS_TOTAL

    assert PYTHON_REQUESTS_TOTAL._name is not None
    assert PYTHON_REQUEST_DURATION._name is not None


def test_register_metrics_idempotent() -> None:
    """Second call to register_metrics does not raise (idempotency guard)."""
    register_metrics()  # first call — may or may not register depending on import order
    register_metrics()  # second call — must be no-op, must not raise


def test_lifespan_calls_setup_logging() -> None:
    """Entering the lifespan context should add a StreamHandler to root logger."""
    root = logging.getLogger()
    stderr_before = [
        h for h in root.handlers if isinstance(h, logging.StreamHandler) and h.stream is sys.stderr
    ]

    async def run():
        async with lifespan(app):
            pass

    import asyncio

    asyncio.run(run())

    # setup_logging adds a stderr StreamHandler; guard-inspect only stderr handlers
    # to avoid false negatives from pytest FileHandler (also a StreamHandler subclass).
    stderr_after = [
        h for h in root.handlers if isinstance(h, logging.StreamHandler) and h.stream is sys.stderr
    ]
    assert len(stderr_after) == len(stderr_before) + 1


def test_settings_uses_env_var(monkeypatch) -> None:
    """Settings should read SIDECAR_SHARED_SECRET from environment."""
    monkeypatch.setenv("SIDECAR_SHARED_SECRET", "test-secret-value")
    from app.main import Settings

    s = Settings()
    assert s.shared_secret == "test-secret-value"


def test_health_endpoint_version() -> None:
    """Health endpoint should return version matching py-api."""
    from fastapi.testclient import TestClient

    client = TestClient(app)
    response = client.get("/health")
    assert response.status_code == 200
    data = response.json()
    assert data["version"] == PY_API_VERSION
    assert data["service"] == "py-api"


def test_import_without_secret_leaves_root_logger_unconfigured() -> None:
    """The empty-secret warning must not install a plain root handler.

    A root-level logging.warning() call runs basicConfig(), and setup_logging()
    would then skip the JSON handler.
    """
    env = {k: v for k, v in os.environ.items() if k != "SIDECAR_SHARED_SECRET"}
    code = "import logging, app.main; print(len(logging.getLogger().handlers))"
    result = subprocess.run(
        [sys.executable, "-c", code], env=env, capture_output=True, text=True, check=True
    )
    assert result.stdout.strip() == "0"
    assert "SIDECAR_SHARED_SECRET is empty" in result.stderr


def test_redis_client_survives_a_failed_startup_ping(monkeypatch) -> None:
    """Redis being down at startup must not disable replay protection for good."""
    import asyncio

    import app.main

    monkeypatch.setenv("REDIS_URL", "redis://127.0.0.1:1/0")

    async def run():
        async with lifespan(app.main.app):
            assert app.main.redis_client is not None

    asyncio.run(run())


def test_json_formatter_keeps_request_fields() -> None:
    import json

    from app.main import JsonFormatter

    record = logging.makeLogRecord(
        {"msg": "GET /", "trace_id": "t", "duration_ms": 12, "status_code": 200}
    )
    line = json.loads(JsonFormatter().format(record))
    assert (line["trace_id"], line["duration_ms"], line["status_code"]) == ("t", 12, 200)


def test_metrics_add_up_all_workers(tmp_path) -> None:
    """With several workers, /metrics must not depend on which one answers."""
    env = os.environ | {"PROMETHEUS_MULTIPROC_DIR": str(tmp_path), "SIDECAR_SHARED_SECRET": "x"}
    worker = "from app.main import *; CombinedMiddleware._record('/a', 'GET', '', 200, 0.1)"
    for _ in range(2):
        subprocess.run([sys.executable, "-c", worker], env=env, check=True)
    result = subprocess.run(
        [sys.executable, "-c", "from app.main import *; print(metrics().body.decode())"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    assert 'python_requests_total{endpoint="/a",method="GET",status="200"} 2.0' in result.stdout
