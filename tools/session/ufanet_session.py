"""Renew the Ufanet session using the Mac's login keychain."""

import base64
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import subprocess
import time
from urllib.error import HTTPError

from ufanet_probe import UFANET, request


SUPPORT = Path(os.environ.get("UFANET_SUPPORT", str(Path.home() / "Library/Application Support/UfanetHomeKit")))
HELPER = SUPPORT / "ufanet-keychain"


class SessionError(RuntimeError):
    pass


@contextmanager
def session_lock():
    SUPPORT.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd = os.open(SUPPORT / "session.lock", os.O_CREAT | os.O_RDWR, 0o600)
    with os.fdopen(fd, "rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def keychain(action, data=None):
    if os.environ.get("UFANET_SUPPORT"):
        path = SUPPORT / "session.json"
        if action == "read":
            try:
                return path.read_bytes()
            except FileNotFoundError as error:
                raise SessionError("Не найден локальный файл сеанса Уфанета") from error
        if action != "write" or data is None:
            raise SessionError("Недопустимая операция с сеансом")
        new = SUPPORT / "session.new"
        fd = os.open(new, os.O_CREAT | os.O_WRONLY | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        new.replace(path)
        return b""
    try:
        process = subprocess.run([HELPER, action], input=data, capture_output=True, timeout=10)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise SessionError("Связка ключей недоступна") from error
    if process.returncode == 3:
        raise SessionError("Сеанс ещё не создан. Нужен первоначальный вход.")
    if process.returncode:
        raise SessionError("Связка ключей отклонила операцию")
    return process.stdout


def save_tokens(tokens):
    pair = {name: tokens.get(name) for name in ("access", "refresh")}
    if not all(isinstance(token, str) and token for token in pair.values()):
        raise SessionError("Уфанет не выдал пару токенов")
    payload = json.dumps(pair).encode()
    keychain("write", payload)
    if keychain("read") != payload:
        raise SessionError("Проверка сохранённого сеанса не прошла")
    return pair


def enroll(tokens):
    with session_lock():
        save_tokens(tokens)


def expires(token):
    try:
        payload = token.split(".")[1]
        claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
        return int(claims["exp"])
    except (IndexError, KeyError, TypeError, ValueError):
        return 0


def load(force_refresh=False, rejected_access=None, maintain=False):
    with session_lock():
        tokens = json.loads(keychain("read"))
        due = expires(tokens["access"]) <= time.time() + 90
        if maintain:
            due = expires(tokens["refresh"]) <= time.time() + 7 * 24 * 60 * 60
        if not force_refresh and tokens["access"] != rejected_access and not due:
            return tokens
        try:
            updated = request(f"{UFANET}/api/v1/auth/refresh/", body={"token": tokens["refresh"]})
        except HTTPError as error:
            if error.code in (401, 403):
                raise SessionError("Уфанет отозвал или просрочил сеанс. Нужен новый вход.") from error
            raise
        return save_tokens(updated)
