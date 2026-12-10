"""A tiny Atlas for the Windows service test: the one gateway, and heartbeats counted to a file."""
import http.server
import sys

PORT, BEATS = int(sys.argv[1]), sys.argv[2]
GATEWAYS = (b'{"gateways":[{"id":"0b9b3c8e-1f0a-4d6e-9a43-5c1b2d3e4f50","source":"openrms",'
            b'"callsign":"N0CALL-10","channelsReadOnly":false,"status":"online","declared":null,"channels":[]}]}')


class Atlas(http.server.BaseHTTPRequestHandler):
    def reply(self, code, body):
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        # A GitHub API with only pre-releases, for install.ps1's latest-version fallback.
        if self.path == "/gh/releases/latest":
            self.reply(404, b'{"message":"Not Found"}')
        elif self.path.startswith("/gh/releases?"):
            self.reply(200, b'[{"tag_name":"v9.9.9","prerelease":true}]')
        elif self.path == "/api/v1/me/gateways":
            self.reply(200, GATEWAYS)
        else:
            self.reply(404, b'{"error":"not_found"}')

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length") or 0))
        if self.path.endswith("/heartbeat"):
            with open(BEATS, "a") as f:
                f.write("beat\n")
            self.reply(200, b'{"ok":true,"at":"2026-12-09T00:00:00Z","warnings":[]}')
        else:
            self.reply(404, b'{"error":"not_found"}')


http.server.HTTPServer(("127.0.0.1", PORT), Atlas).serve_forever()
