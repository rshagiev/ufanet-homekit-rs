#!/usr/bin/env python3
"""One-shot, read-only Ufanet check with local phone confirmation."""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from html import escape
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import re
import secrets
import time
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, quote, urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


UFANET = "https://dom.ufanet.ru"
PHONE_AUTH = f"{UFANET}/api/v4/phone_auth/call"
API_ERRORS = (HTTPError, URLError, TimeoutError, KeyError, TypeError, ValueError, AttributeError)


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def request(url, *, body=None, auth=None, post=False, raw=False):
    headers = {"User-Agent": "okhttp/4.9.0", "Accept": "application/json"}
    if auth:
        headers["Authorization"] = auth
    if body is not None:
        headers["Content-Type"] = "application/json"
    req = Request(
        url, headers=headers,
        data=json.dumps(body).encode() if body is not None else None,
        method="POST" if post or body is not None else "GET",
    )
    with build_opener(NoRedirect()).open(req, timeout=8) as response:
        data = response.read(2 * 1024 * 1024)
    return data if raw else json.loads(data)


def phone_post(step, body):
    return request(f"{PHONE_AUTH}/{step}/", body=body)["data"]


def items(response):
    if isinstance(response, dict):
        response = response["results"]
    if not isinstance(response, list) or not all(isinstance(row, dict) for row in response):
        raise ValueError("Unexpected result list")
    return response


def provider_host(value):
    if not isinstance(value, str) or not re.fullmatch(
        r"(?:[a-z0-9-]+\.)*(?:ucams\.ru|ufanet\.ru)", value.lower()
    ):
        raise ValueError("Unrecognized provider hostname")
    return value.lower()


def probe_camera(camera):
    server = camera.get("servers") or camera.get("server") or {}
    identifier = quote(str(camera["number"]), safe="")
    token = camera.get("token_l")
    if not token:
        return {"токен": "отсутствует"}
    checks = (
        ("HLS", "domain", f"/{identifier}/index.m3u8", {"token": token, "tracks": "v1a1"}, b"#EXTM3U"),
        ("JPEG", "screenshot_domain", f"/api/v0/screenshots/{identifier}~600.jpg", {"token": token}, b"\xff\xd8\xff"),
    )
    result = {}
    for label, host_key, path, params, signature in checks:
        try:
            host = provider_host(server.get(host_key))
            data = request(f"https://{host}{path}?{urlencode(params)}", raw=True)
            result[label] = "доступен" if data.startswith(signature) else "неожиданный ответ"
        except API_ERRORS as error:
            result[label] = failure(error)
    return result


def check_cameras(cameras, camera_ids):
    by_id = {str(camera.get("number")): camera for camera in cameras}
    with ThreadPoolExecutor(max_workers=4) as pool:
        return list(pool.map(
            lambda cid: probe_camera(by_id[cid]) if cid in by_id else {"камера": "не найдена"},
            camera_ids,
        ))


def check_video(auth, camera_ids):
    try:
        cameras = items(request(f"{UFANET}/api/v1/cctv/", auth=auth))
        direct = check_cameras(cameras, camera_ids)
        pending = [cid for cid, status in zip(camera_ids, direct) if status.get("HLS") != "доступен"]
        result = {"Мой умный дом": direct}
    except API_ERRORS as error:
        result = {"Мой умный дом": failure(error)}
        pending = camera_ids
    if not pending:
        return result

    stage = "сервер по договору"
    try:
        contracts = items(request(f"{UFANET}/api/v0/contract/", auth=auth))
        hosts = set()
        for contract in contracts:
            config = (contract.get("isp_org") or {}).get("cams_server") or {}
            url = config.get("url")
            if url:
                hosts.add(provider_host(urlsplit(url).hostname))
        if len(hosts) != 1:
            result[stage] = "не удалось однозначно определить"
            return result
        base = f"https://{hosts.pop()}"
        stage = "авторизация сервера видео"
        token = request(f"{base}/api/v0/auth/?ttl=20800", auth=auth, post=True)["token"]
        stage = "камеры на сервере по договору"
        fallback = items(request(
            f"{base}/api/v0/cameras/this/?lang=ru", auth=f"Bearer {token}",
            body={"fields": ["number", "server", "token_l"], "numbers": pending,
                  "token_l_ttl": 20800, "page": 1, "page_size": len(pending)},
        ))
        result[stage] = check_cameras(fallback, pending)
    except API_ERRORS as error:
        result[stage] = failure(error)
    return result


def run_check(access):
    auth = f"JWT {access}"
    doors = items(request(f"{UFANET}/api/v0/skud/shared/", auth=auth))
    camera_ids = list(dict.fromkeys(str(d["cctv_number"]) for d in doors if d.get("cctv_number")))
    result = {"домофонов": len(doors), "с привязанной камерой": sum(bool(d.get("cctv_number")) for d in doors)}
    try:
        history = items(request(f"{UFANET}/api/v1/skuds/call-history/?page=1&page_size=20", auth=auth))
        by_camera = Counter(str(call.get("camera_number")) for call in history)
        result["история"] = {"прочитано записей": len(history), "по камерам в выборке": [by_camera[c] for c in camera_ids]}
    except API_ERRORS as error:
        result["история"] = failure(error)

    if camera_ids:
        result["прямое видео"] = check_video(auth, camera_ids)
    return result


def failure(error):
    if isinstance(error, HTTPError):
        return f"HTTP {error.code}"
    if isinstance(error, (URLError, TimeoutError)):
        return "сетевая ошибка"
    return "неожиданный формат ответа"


STYLE = """
  :root { color-scheme: light dark; font: 17px/1.55 system-ui, sans-serif; }
  main { max-width: 34rem; margin: 9vh auto; padding: 0 1.2rem; }
  h1 { font-size: 1.8rem; line-height: 1.18; letter-spacing: -.03em; }
  form { display: grid; gap: .85rem; margin-top: 1.4rem; }
  input, button, select { font: inherit; padding: .64rem .85rem; border-radius: .5rem; border: 1px solid GrayText; }
  button { background: #2358bf; border-color: #2358bf; color: white; cursor: pointer; }
  label { display: grid; gap: .35rem; }
  .status { border-left: 3px solid #4883df; padding-left: .8rem; }
  pre { white-space: pre-wrap; overflow-wrap: anywhere; }
"""


class ProbePage(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def show(self, content, *, note="", status=200):
        notice = f'<p class="status" role="status">{escape(note)}</p>' if note else ""
        html = f'''<!doctype html><html lang="ru"><meta charset="utf-8">
        <meta name="viewport" content="width=device-width, initial-scale=1">
        <title>Проверка домофонов Уфанета</title><style>{STYLE}</style>
        <main><h1>Проверка домофонов Уфанета</h1>{notice}{content}</main></html>'''.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Referrer-Policy", "same-origin")
        self.send_header("Content-Length", str(len(html)))
        self.end_headers()
        self.wfile.write(html)

    def form(self, action, content, label):
        return f'''<form action="/{action}" method="post" autocomplete="off">
        <input type="hidden" name="csrf" value="{self.server.csrf}">{content}
        <button>{label}</button></form>'''

    def home(self, note=""):
        self.show('''<p>Подключение сохраняет сессию Уфанета в Связке ключей этого Mac.
        Номер телефона будет отправлен Уфанету для подтверждения звонком.</p>'''
        + self.form("start", '''<label>Номер телефона по договору
        <input type="tel" name="phone" placeholder="+7" maxlength="32" required></label>''', "Получить номер для звонка"), note=note)

    def waiting(self, note=""):
        self.show(f'''<p>Позвони с номера по договору на <strong>{escape(self.server.call_number)}</strong>.
        После звонка нажми кнопку.</p>''' + self.form("confirm", "", "Я позвонил"), note=note)

    def choose(self):
        options = "".join(
            f'<option value="{i}">{escape(contract_label(row, i))}</option>'
            for i, row in enumerate(self.server.contracts)
        )
        self.show(self.form("check", f'<label>Договор <select name="contract">{options}</select></label>', "Проверить доступ"))

    def do_GET(self):
        if self.path != "/" or self.headers.get("Host") != self.server.host:
            self.send_error(404)
        elif self.server.result is not None:
            self.show_result()
        else:
            self.home()

    def do_POST(self):
        if self.headers.get("Host") != self.server.host or self.headers.get("Origin") != self.server.url:
            self.send_error(403)
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 4096:
                self.send_error(400)
                return
            data = parse_qs(self.rfile.read(size).decode(), max_num_fields=5)
            if not secrets.compare_digest(data.get("csrf", [""])[0], self.server.csrf):
                self.send_error(403)
                return
            if self.path == "/start":
                self.start_call(data["phone"][0])
            elif self.path == "/confirm" and self.server.request_id:
                self.confirm_call()
            elif self.path == "/check" and self.server.contracts:
                choice = int(data["contract"][0])
                if not 0 <= choice < len(self.server.contracts):
                    raise ValueError("Invalid contract selection")
                self.check(self.server.contracts[choice]["id"])
            else:
                self.home("Начни новую попытку входа.")
        except (HTTPError, URLError, TimeoutError, ValueError, KeyError, TypeError, AttributeError) as error:
            outcome = failure(error)
            print(f"Проверка остановилась на шаге {self.path if self.path in {'/start', '/confirm', '/check'} else 'форма'}: {outcome}", flush=True)
            self.home(f"Уфанет не завершил запрос ({outcome}). Можно начать заново.")

    def start_call(self, phone):
        digits = re.sub(r"[^0-9]", "", phone)
        if len(digits) == 10:
            digits = "7" + digits
        if not re.fullmatch(r"[78]\d{10}", digits):
            self.home("Введи российский номер телефона по договору.")
            return
        self.server.clear()
        reply = phone_post("init", {"phone": "+7" + digits[1:], "application_id": "ru.ufanet.smarthome", "country_id": 1})
        number = str(reply["phone_to_call"])
        if not re.fullmatch(r"\+?[0-9() -]{4,24}", number):
            raise ValueError("Unexpected call number")
        self.server.call_number = number
        self.server.request_id = reply["request_id"]
        self.waiting()

    def confirm_call(self):
        reply = phone_post("contact_list", {"request_id": self.server.request_id}) or {}
        self.server.contracts = reply.get("contracts") or []
        if len(self.server.contracts) == 1:
            self.check(self.server.contracts[0]["id"])
        elif self.server.contracts:
            self.choose()
        else:
            self.waiting("Уфанет ещё не подтвердил звонок. Если ты уже позвонил, подожди несколько секунд и нажми снова.")

    def check(self, contract_id):
        request_id = self.server.request_id
        self.server.clear()
        tokens = phone_post("apply", {"request_id": request_id, "contract_id": int(contract_id)})
        from ufanet_session import SessionError, enroll

        try:
            enroll(tokens)
        except SessionError as error:
            self.home(str(error))
            print(str(error), flush=True)
            return
        print("Сеанс сохранён и прочитан из Связки ключей", flush=True)
        self.server.result = {"сеанс": "сохранён в Связке ключей", **run_check(tokens["access"])}
        print("Результат проверки:", json.dumps(self.server.result, ensure_ascii=False), flush=True)
        self.show_result()

    def show_result(self):
        report = escape(json.dumps(self.server.result, ensure_ascii=False, indent=2))
        self.show(f"<p>Проверка завершена.</p><pre>{report}</pre>")


def contract_label(contract, index):
    title = contract.get("title") or f"Договор {index + 1}"
    addresses = [
        address["string_view"] for address in contract.get("addresses") or []
        if isinstance(address, dict) and isinstance(address.get("string_view"), str)
    ]
    return " · ".join([str(title), *addresses])


class ProbeServer(HTTPServer):
    timeout = 1

    def __init__(self, port=0):
        super().__init__(("127.0.0.1", port), ProbePage)
        self.host = f"127.0.0.1:{self.server_port}"
        self.url = f"http://{self.host}"
        self.csrf = secrets.token_urlsafe(24)
        self.result = None
        self.clear()

    def clear(self):
        self.request_id = None
        self.call_number = None
        self.contracts = []

    def get_request(self):
        connection, address = super().get_request()
        connection.settimeout(5)
        return connection, address


def serve(port=0):
    with ProbeServer(port) as server:
        print(server.url, flush=True)
        deadline = time.monotonic() + 20 * 60
        while time.monotonic() < deadline:
            server.handle_request()


if __name__ == "__main__":
    serve()
