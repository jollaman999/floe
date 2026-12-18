# Runs in the Windows VM's container (dockur/windows): a small HTTP server the
# guest's agent polls, because the guest's SMB view of the shared folder
# does not notice files added after it first looked.
#   GET /a             the agent (agent.ps1)
#   GET /next          the oldest *.ps1 in /shared/q, removed from the queue; 204 if none
#   GET /file/NAME     a file from /shared
#   PUT /put/NAME      writes /shared/NAME
# usage: srv.py PORT
import os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SHARED = "/shared"
Q = os.path.join(SHARED, "q")


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, body=b""):
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/a":
            return self.reply(200, open(os.path.join(SHARED, "agent.ps1"), "rb").read())
        if self.path == "/next":
            names = sorted(n for n in os.listdir(Q) if n.endswith(".ps1"))
            if not names:
                return self.reply(204)
            p = os.path.join(Q, names[0])
            body = open(p, "rb").read()
            os.unlink(p)
            return self.reply(200, body)
        if self.path.startswith("/file/"):
            p = os.path.join(SHARED, os.path.basename(self.path))
            if os.path.isfile(p):
                return self.reply(200, open(p, "rb").read())
        self.reply(404)

    def do_PUT(self):
        n = int(self.headers.get("Content-Length", "0"))
        data = self.rfile.read(n)
        if self.path.startswith("/put/"):
            with open(os.path.join(SHARED, os.path.basename(self.path)), "wb") as f:
                f.write(data)
            return self.reply(200)
        self.reply(404)


ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1])), H).serve_forever()
