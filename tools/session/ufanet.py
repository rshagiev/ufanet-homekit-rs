#!/usr/bin/env python3
"""Manage the intercoms available to the authorized Ufanet account."""

import argparse
from datetime import datetime
import hashlib
import json
from urllib.error import HTTPError

from ufanet_probe import API_ERRORS, UFANET, failure, items, request, run_check, serve
from ufanet_session import SessionError, expires, load


def intercoms(auth):
    return items(request(f"{UFANET}/api/v0/skud/shared/", auth=auth))


def reference(device):
    return hashlib.sha256(str(device["id"]).encode()).hexdigest()[:12]


def device_summary(device, addresses=False):
    result = {
        "ref": reference(device),
        "type": device.get("role"),
        "model": device.get("model"),
        "scope": device.get("scope"),
        "camera": bool(device.get("cctv_number")),
        "opening": device.get("open_type"),
    }
    if addresses:
        result.update({key: device[key] for key in ("address", "title", "name", "porch") if device.get(key)})
    return result


def with_authorization(operation):
    access = load()["access"]
    try:
        return operation(f"JWT {access}")
    except HTTPError as error:
        if error.code != 401:
            raise
        access = load(rejected_access=access)["access"]
        return operation(f"JWT {access}")


def locate_door(ref):
    def lookup(auth):
        candidates = [device for device in intercoms(auth) if reference(device) == ref]
        if len(candidates) != 1:
            raise SessionError("Домофон не найден или идентификатор неоднозначен")
        door = candidates[0]
        device_id = str(door["id"])
        if not device_id.isascii() or not device_id.isdecimal():
            raise SessionError("Неподдерживаемый идентификатор домофона")
        if door.get("open_type") not in ("http", None):
            raise SessionError("У домофона другой способ открытия")
        return auth, door, device_id
    return with_authorization(lookup)


def open_door(ref, dry_run):
    auth, door, device_id = locate_door(ref)
    if dry_run:
        return {"dry_run": True, "device": device_summary(door)}
    try:
        response = request(f"{UFANET}/api/v0/skud/shared/{device_id}/open/?door=1", auth=auth)
    except API_ERRORS as error:
        raise SessionError(f"Открытие не подтверждено ({failure(error)}). Запрос отправляется один раз.") from error
    if not isinstance(response, dict) or response.get("result") is not True:
        raise SessionError("Уфанет не подтвердил открытие")
    return {"ref": ref, "accepted": True}


def history(auth):
    refs = {str(d["cctv_number"]): reference(d) for d in intercoms(auth) if d.get("cctv_number")}
    rows = items(request(f"{UFANET}/api/v1/skuds/call-history/?page=1&page_size=20", auth=auth))
    return [{"ref": refs.get(str(row.get("camera_number"))), "called_at": row.get("called_at")} for row in rows]


def expires_at(token):
    value = expires(token)
    return datetime.fromtimestamp(value).astimezone().isoformat(timespec="seconds") if value else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("login", help="однократный вход с сохранением в Связке ключей")
    commands.add_parser("check", help="проверить оба домофона, историю и видео")
    commands.add_parser("history", help="прочитать последние вызовы")
    session = commands.add_parser("session", help="проверить сохранённую сессию")
    renewal = session.add_mutually_exclusive_group()
    renewal.add_argument("--refresh", action="store_true", help="проверить обновление токенов в Уфанете")
    renewal.add_argument("--maintain", action="store_true", help="обновить, если срок refresh подходит к концу")
    devices = commands.add_parser("devices", help="получить доступные домофоны и стабильные ref")
    devices.add_argument("--addresses", action="store_true", help="показать адреса в локальном выводе")
    opening = commands.add_parser("open", help="открыть конкретный домофон по ref")
    opening.add_argument("ref")
    opening.add_argument("--dry-run", action="store_true", help="проверить выбор без физического действия")
    args = parser.parse_args()
    try:
        if args.command == "login":
            serve()
            return
        if args.command == "session":
            tokens = load(force_refresh=args.refresh, maintain=args.maintain)
            result = {"keychain": True, "access_expires_at": expires_at(tokens["access"]),
                      "refresh_expires_at": expires_at(tokens["refresh"])}
        elif args.command == "devices":
            result = with_authorization(lambda auth: [device_summary(d, args.addresses) for d in intercoms(auth)])
        elif args.command == "history":
            result = with_authorization(history)
        elif args.command == "check":
            result = with_authorization(lambda auth: run_check(auth.removeprefix("JWT ")))
        else:
            result = open_door(args.ref, args.dry_run)
    except SessionError as error:
        parser.exit(1, f"{error}\n")
    except API_ERRORS as error:
        parser.exit(1, f"Уфанет: {failure(error)}\n")
    print(json.dumps(result, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
