#!/usr/bin/env python3
"""Serves this folder for the demos. `./serve.py [port]`, 8080 if none is given.

Unlike `python3 -m http.server`, it tells the browser to ask again for every file, so a rebuild
shows on the next load, and it shows `.md` and `.rs` files as text.
"""

import http.server
import pathlib
import sys


class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map = {
        **http.server.SimpleHTTPRequestHandler.extensions_map,
        ".md": "text/plain; charset=utf-8",
        ".rs": "text/plain; charset=utf-8",
        ".wasm": "application/wasm",
    }

    def do_GET(self):
        if self.path == "/":
            self.send_response(302)
            self.send_header("Location", "/gallery/www/")
            self.end_headers()
        else:
            super().do_GET()

    def end_headers(self):
        self.send_header("Cache-Control", "no-cache")
        super().end_headers()


port = int(sys.argv[1]) if len(sys.argv) > 1 else 8080
root = str(pathlib.Path(__file__).resolve().parent)


def handler(*args):
    return Handler(*args, directory=root)


with http.server.ThreadingHTTPServer(("127.0.0.1", port), handler) as server:
    print(f"gallery: http://localhost:{port}/")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
