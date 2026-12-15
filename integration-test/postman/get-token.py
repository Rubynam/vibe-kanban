"""Đăng nhập GitHub vào remote server và lấy access_token cho bộ Postman.

Làm đúng các bước của app: tạo app_verifier, gọi /v1/oauth/web/init, mở trình
duyệt tới authorize_url, nhận app_code ở một cổng localhost, rồi gọi
/v1/oauth/web/redeem.

    python3 get-token.py                      # server ở http://localhost:3100
    python3 get-token.py --base-url http://localhost:3000

Kết quả ghi vào remote-server-token.postman_environment.json (đã gitignore):
import file đó vào Postman và chọn nó làm environment.
"""

import argparse
import hashlib
import http.server
import json
import secrets
import shutil
import subprocess
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request
import uuid
import webbrowser
from pathlib import Path

HERE = Path(__file__).resolve().parent
TOKEN_ENV = HERE / "remote-server-token.postman_environment.json"


def post_json(url: str, body: dict) -> dict:
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return json.load(resp)
    except urllib.error.HTTPError as err:
        sys.exit(f"{url} -> {err.code}: {err.read().decode(errors='replace')}")
    except urllib.error.URLError as err:
        sys.exit(f"Không gọi được {url}: {err.reason}. Remote server đã chạy chưa?")


def wait_for_callback(port: int, timeout: int) -> dict:
    """Mở một server nhỏ ở 127.0.0.1:port, trả về query của lần gọi đầu tiên."""
    result: dict = {}
    done = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            query = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
            if not query:
                self.send_response(404)
                self.end_headers()
                return
            result.update({k: v[0] for k, v in query.items()})
            ok = "app_code" in result
            self.send_response(200 if ok else 400)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.end_headers()
            msg = (
                "Đăng nhập xong, quay lại terminal."
                if ok
                else f"Đăng nhập lỗi: {result.get('error', 'không có app_code')}"
            )
            self.wfile.write(f"<p>{msg}</p>".encode())
            done.set()

        def log_message(self, *args):
            pass

    server = http.server.HTTPServer(("127.0.0.1", port), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    finished = done.wait(timeout)
    server.shutdown()
    if not finished:
        sys.exit(f"Hết {timeout}s mà chưa nhận được app_code.")
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base-url", default="http://localhost:3100")
    parser.add_argument("--provider", default="github")
    parser.add_argument("--port", type=int, default=8765, help="cổng nhận callback")
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--no-browser", action="store_true", help="chỉ in URL, không tự mở")
    args = parser.parse_args()

    base = args.base_url.rstrip("/")
    verifier = secrets.token_urlsafe(48)
    challenge = hashlib.sha256(verifier.encode()).hexdigest()
    return_to = f"http://127.0.0.1:{args.port}/callback"

    init = post_json(
        f"{base}/v1/oauth/web/init",
        {"provider": args.provider, "return_to": return_to, "app_challenge": challenge},
    )
    authorize_url = init["authorize_url"]
    print(f"Mở trình duyệt để đăng nhập {args.provider}:\n  {authorize_url}")
    if not args.no_browser:
        webbrowser.open(authorize_url)

    callback = wait_for_callback(args.port, args.timeout)
    if "app_code" not in callback:
        sys.exit(f"Đăng nhập lỗi: {callback}")

    tokens = post_json(
        f"{base}/v1/oauth/web/redeem",
        {
            "handoff_id": callback.get("handoff_id", init["handoff_id"]),
            "app_code": callback["app_code"],
            "app_verifier": verifier,
        },
    )

    env = {
        "id": str(uuid.uuid5(uuid.NAMESPACE_URL, "vk-postman/env-token")),
        "name": "Remote server – local (đã đăng nhập)",
        "values": [
            {"key": "base_url", "value": base, "type": "default", "enabled": True},
            {"key": "access_token", "value": tokens["access_token"], "type": "secret", "enabled": True},
            {"key": "refresh_token", "value": tokens["refresh_token"], "type": "secret", "enabled": True},
        ],
        "_postman_variable_scope": "environment",
    }
    TOKEN_ENV.write_text(json.dumps(env, indent=2, ensure_ascii=False) + "\n")
    TOKEN_ENV.chmod(0o600)

    print(f"\nĐã lưu token vào {TOKEN_ENV}")
    print("Import file đó vào Postman và chọn environment 'Remote server – local (đã đăng nhập)'.")
    if shutil.which("pbcopy"):
        subprocess.run(["pbcopy"], input=tokens["access_token"].encode(), check=False)
        print("access_token cũng đã được chép vào clipboard.")


if __name__ == "__main__":
    main()
