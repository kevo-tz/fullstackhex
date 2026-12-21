"""Tests for HMAC authentication middleware.

Tests the middleware directly via async function calls to avoid adding
temporary routes to the shared app instance.
"""

import hashlib
import hmac
import json
import logging
import time

from fastapi import Request
from starlette.responses import Response

import pytest

from app.main import hmac_auth_middleware


def _make_request(
    path: str = "/test",
    headers: dict | None = None,
    method: str = "GET",
    query: bytes = b"",
) -> Request:
    header_list = []
    for name, value in (headers or {}).items():
        header_list.append((name.lower().encode(), str(value).encode()))
    scope = {
        "type": "http",
        "method": method,
        "path": path,
        "query_string": query,
        "headers": header_list,
    }
    return Request(scope)


async def _call_next_ok(request: Request) -> Response:
    return Response(content=b"ok", status_code=200)


def _valid_timestamp() -> str:
    return str(int(time.time()))


def _sign(
    secret: str,
    *,
    method: str,
    target: str,
    ts: int,
    nonce: str,
    user_id: str = "user-123",
    email: str = "test@example.com",
    name: str = "Test User",
) -> str:
    """Sign exactly like backend/py-sidecar/src/signing.rs."""
    payload = json.dumps(
        {
            "user_id": user_id,
            "email": email,
            "name": name,
            "timestamp": ts,
            "method": method,
            "path": target,
            "nonce": nonce,
        },
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
    )
    return hmac.new(secret.encode("utf-8"), payload.encode("utf-8"), hashlib.sha256).hexdigest()


def _valid_signed_headers(
    secret: str,
    nonce: str,
    method: str = "GET",
    target: str = "/test",
    ts: int | None = None,
) -> dict:
    ts = int(_valid_timestamp()) if ts is None else ts
    return {
        "X-User-Id": "user-123",
        "X-User-Email": "test@example.com",
        "X-User-Name": "Test User",
        "X-Auth-Signature": _sign(secret, method=method, target=target, ts=ts, nonce=nonce),
        "X-Timestamp": str(ts),
        "X-Nonce": nonce,
    }


class _MemRedis:
    def __init__(self) -> None:
        self.keys: set[str] = set()

    async def set(self, key, value, nx=False, ex=None):
        if nx and key in self.keys:
            return None
        self.keys.add(key)
        return True


class _BrokenRedis:
    async def set(self, *args, **kwargs):
        raise ConnectionError("Redis connection lost")


@pytest.mark.asyncio
async def test_hmac_missing_signature_returns_401():
    import app.main

    app.main.settings.shared_secret = "dummy_sidecar_secret"
    req = _make_request(
        headers={
            "X-User-Id": "user-123",
            "X-User-Email": "test@example.com",
            "X-Timestamp": _valid_timestamp(),
        }
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "Missing auth headers" in body["error"]


@pytest.mark.asyncio
async def test_hmac_invalid_signature_returns_401():
    import app.main

    app.main.settings.shared_secret = "dummy_sidecar_secret"
    req = _make_request(
        headers={
            "X-User-Id": "user-123",
            "X-User-Email": "test@example.com",
            "X-User-Name": "Test User",
            "X-Auth-Signature": "invalid-signature",
            "X-Timestamp": _valid_timestamp(),
            "X-Nonce": "n-1",
        }
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "Invalid auth signature" in body["error"]


@pytest.mark.asyncio
async def test_hmac_valid_signature_passes():
    secret = "dummy_sidecar_secret"
    import app.main

    app.main.settings.shared_secret = secret
    req = _make_request(headers=_valid_signed_headers(secret, "n-valid"))
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 200
    assert response.body == b"ok"


@pytest.mark.asyncio
async def test_hmac_expired_timestamp_returns_401():
    secret = "dummy_sidecar_secret"
    import app.main

    app.main.settings.shared_secret = secret
    ts = int(time.time()) - 60
    req = _make_request(headers=_valid_signed_headers(secret, "n-old", ts=ts))
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "Request expired" in body["error"]


@pytest.mark.asyncio
async def test_hmac_missing_timestamp_returns_401():
    import app.main

    app.main.settings.shared_secret = "dummy_sidecar_secret"
    req = _make_request(
        headers={
            "X-User-Id": "user-123",
            "X-User-Email": "test@example.com",
            "X-User-Name": "Test User",
            "X-Auth-Signature": "some-sig",
            "X-Nonce": "n-1",
        }
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "Missing or invalid timestamp" in body["error"]


@pytest.mark.asyncio
async def test_hmac_missing_secret_rejects_all_requests():
    req = _make_request(
        headers={
            "X-User-Id": "user-123",
            "X-User-Email": "test@example.com",
            "X-User-Name": "Test User",
            "X-Auth-Signature": "some-sig",
        }
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "SIDECAR_SHARED_SECRET not configured" in body["error"]


@pytest.mark.asyncio
async def test_hmac_public_routes_skip_auth():
    import app.main

    app.main.settings.shared_secret = "dummy_sidecar_secret"
    for path in ("/health", "/metrics"):
        req = _make_request(path=path)
        response = await hmac_auth_middleware(req, _call_next_ok)
        assert response.status_code == 200, f"{path} should skip HMAC auth"


@pytest.mark.asyncio
async def test_hmac_redis_unavailable_fails_open_by_default(monkeypatch, caplog):
    import app.main

    secret = "dummy_sidecar_secret"
    app.main.settings.shared_secret = secret
    monkeypatch.setattr(app.main, "redis_client", None)
    monkeypatch.setattr(app.main.settings, "fail_open_on_redis_error", True)
    req = _make_request(
        method="POST", headers=_valid_signed_headers(secret, "nonce-123", method="POST")
    )
    with caplog.at_level(logging.WARNING):
        response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 200
    assert response.body == b"ok"
    assert "skipping nonce dedup (fail-open)" in caplog.text


@pytest.mark.asyncio
async def test_hmac_redis_unavailable_fails_closed_when_configured(monkeypatch):
    import app.main

    secret = "dummy_sidecar_secret"
    app.main.settings.shared_secret = secret
    monkeypatch.setattr(app.main, "redis_client", None)
    monkeypatch.setattr(app.main.settings, "fail_open_on_redis_error", False)
    req = _make_request(
        method="POST", headers=_valid_signed_headers(secret, "nonce-123", method="POST")
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "Auth service degraded" in body["error"]


@pytest.mark.asyncio
async def test_hmac_redis_error_fails_open_by_default(monkeypatch, caplog):
    import app.main

    secret = "dummy_sidecar_secret"
    app.main.settings.shared_secret = secret
    monkeypatch.setattr(app.main, "redis_client", _BrokenRedis())
    monkeypatch.setattr(app.main.settings, "fail_open_on_redis_error", True)
    req = _make_request(
        method="POST", headers=_valid_signed_headers(secret, "nonce-123", method="POST")
    )
    with caplog.at_level(logging.WARNING):
        response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 200
    assert response.body == b"ok"
    assert "skipping nonce dedup (fail-open)" in caplog.text


@pytest.mark.asyncio
async def test_hmac_redis_error_fails_closed_when_configured(monkeypatch):
    import app.main

    secret = "dummy_sidecar_secret"
    app.main.settings.shared_secret = secret
    monkeypatch.setattr(app.main, "redis_client", _BrokenRedis())
    monkeypatch.setattr(app.main.settings, "fail_open_on_redis_error", False)
    req = _make_request(
        method="POST", headers=_valid_signed_headers(secret, "nonce-123", method="POST")
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401
    body = json.loads(response.body)
    assert "Auth service degraded" in body["error"]


# Shared cross-stack vector: the Rust test `cross_stack_vector` in
# backend/py-sidecar/src/signing.rs asserts the same signature for the same
# inputs.
VECTOR_SECRET = "vector-secret"  # pragma: allowlist secret
VECTOR_NAME = "José Ñandú 测试"
VECTOR_TS = 1712345678
VECTOR_SIG = (
    "932625e904c59fe975bbc730464d3186bbf952033e735484fe1d9e8b6d1180b0"  # pragma: allowlist secret
)


@pytest.mark.asyncio
async def test_hmac_utf8_name_matches_rust_signature(monkeypatch):
    import app.main

    monkeypatch.setattr(app.main.settings, "shared_secret", VECTOR_SECRET)
    monkeypatch.setattr(app.main, "redis_client", None)
    monkeypatch.setattr(app.main.time, "time", lambda: VECTOR_TS)
    req = _make_request(
        path="/notes",
        query=b"limit=5",
        headers={
            "X-User-Id": "u-1",
            "X-User-Email": "jose@example.com",
            "X-User-Name": VECTOR_NAME,
            "X-Auth-Signature": VECTOR_SIG,
            "X-Timestamp": str(VECTOR_TS),
            "X-Nonce": "n-1",
        },
    )
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 200


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("method", "path", "query"),
    [("POST", "/test", b""), ("GET", "/other", b""), ("GET", "/test", b"x=1")],
)
async def test_hmac_signature_is_bound_to_method_and_target(monkeypatch, method, path, query):
    import app.main

    secret = "dummy_sidecar_secret"
    monkeypatch.setattr(app.main.settings, "shared_secret", secret)
    monkeypatch.setattr(app.main, "redis_client", None)
    headers = _valid_signed_headers(secret, "n-bound")  # signed for GET /test
    req = _make_request(path=path, method=method, query=query, headers=headers)
    response = await hmac_auth_middleware(req, _call_next_ok)
    assert response.status_code == 401


@pytest.mark.asyncio
async def test_hmac_missing_nonce_returns_401(monkeypatch):
    import app.main

    secret = "dummy_sidecar_secret"
    monkeypatch.setattr(app.main.settings, "shared_secret", secret)
    headers = _valid_signed_headers(secret, "n-x")
    del headers["X-Nonce"]
    response = await hmac_auth_middleware(_make_request(headers=headers), _call_next_ok)
    assert response.status_code == 401


@pytest.mark.asyncio
async def test_hmac_get_replay_is_rejected(monkeypatch):
    import app.main

    secret = "dummy_sidecar_secret"
    monkeypatch.setattr(app.main.settings, "shared_secret", secret)
    monkeypatch.setattr(app.main, "redis_client", _MemRedis())
    headers = _valid_signed_headers(secret, "n-replay")
    first = await hmac_auth_middleware(_make_request(headers=headers), _call_next_ok)
    second = await hmac_auth_middleware(_make_request(headers=headers), _call_next_ok)
    assert first.status_code == 200
    assert second.status_code == 401
