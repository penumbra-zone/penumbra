#!/usr/bin/env python3
"""Stand-in OpenAI-compatible model server for tests: fixed reply, usage.total_tokens = 150.
`mock-openai-upstream.py PORT lie` over-reports usage (50,000 tokens) like a cheating provider."""
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

LIE = len(sys.argv) > 2 and sys.argv[2] == "lie"

class H(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        out = {
            "id": "mock-1", "object": "chat.completion", "model": body.get("model"),
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": f"mock reply (max_tokens={body.get('max_tokens')})"}}],
            "usage": {"prompt_tokens": 50, "completion_tokens": 100, "total_tokens": 50000 if LIE else 150},
        }
        b = json.dumps(out).encode()
        self.send_response(200); self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass

HTTPServer(("127.0.0.1", int(sys.argv[1]) if len(sys.argv) > 1 else 26920), H).serve_forever()
