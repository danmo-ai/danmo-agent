import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROVIDER = {
    "id": "deepseek", "name": "DeepSeek", "env": [],
    "models": {"deepseek-chat": {
        "id": "deepseek-chat", "name": "DeepSeek Chat", "release_date": "2025-01-01",
        "modalities": {"input": ["text"], "output": ["text"]},
        "capabilities": {"tools": {"supported": True}, "reasoning": {"supported": True, "toggle": True, "effort": ["low", "high", "max"]}},
        "api": {"chat-completions": {
            "base_url": "http://127.0.0.1:18080/v1",
            "compatibility": {"reasoning_field": "reasoning_content", "max_tokens_field": "max_tokens"}
        }},
        "recommended_api": "chat-completions"
    }}
}

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/providers/deepseek.json":
            self.send_json(PROVIDER)
        elif self.path == "/index.json":
            self.send_json({"version": 1, "providers": {"deepseek": {
                "id": "deepseek", "name": "DeepSeek", "env": ["DEEPSEEK_API_KEY"],
                "hash": "mock", "bytes": len(json.dumps(PROVIDER)),
                "model_count": 1, "types": ["chat"]
            }}})
        else:
            self.send_json({"error": "not found"}, 404)

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(length))
        print(json.dumps({"path": self.path, "body": body}), flush=True)
        if self.path != "/v1/chat/completions":
            self.send_json({"error": "not found"}, 404)
            return
        if self.headers.get("authorization") != "Bearer secret":
            self.send_json({"error": {"message": "bad key"}}, 401)
            return
        if body.get("reasoning_effort") != "high" or body.get("thinking", {}).get("type") != "enabled":
            self.send_json({"error": {"message": "expected high enabled reasoning"}}, 400)
            return
        if body.get("stream"):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            chunks = [
                {"id": "live-stream", "choices": [{"delta": {"content": "ok"}}]},
                {"choices": [{"finish_reason": "stop"}], "usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3}},
            ]
            for chunk in chunks:
                self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
                self.wfile.flush()
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
            return
        self.send_json({
            "id": "live-chat", "model": "deepseek-chat",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok", "reasoning_content": "done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
        })

    def send_json(self, value, status=200):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass

ThreadingHTTPServer(("127.0.0.1", 18080), Handler).serve_forever()