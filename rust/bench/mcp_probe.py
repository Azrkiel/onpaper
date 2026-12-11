import json, subprocess, sys, time
cmd = sys.argv[1:]
p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
def send(m):
    p.stdin.write(json.dumps(m) + "\n"); p.stdin.flush()
def recv():
    return json.loads(p.stdout.readline())
send({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}})
init = recv(); print("server:", init["result"]["serverInfo"], "protocol:", init["result"]["protocolVersion"])
send({"jsonrpc":"2.0","method":"notifications/initialized"})
send({"jsonrpc":"2.0","id":2,"method":"tools/list"})
tools = recv()["result"]["tools"]
for t in tools: print("tool:", t["name"], "| params:", list(t["inputSchema"].get("properties",{})))
send({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"find","arguments":{"query":"protein structure"}}})
print("find:", json.dumps(recv()["result"])[:300])
send({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read","arguments":{"id":999}}})
print("read 999:", json.dumps(recv()["result"])[:300])
send({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"check","arguments":{"reference":"not a doi"}}})
print("check bad:", json.dumps(recv()["result"])[:300])
p.stdin.close(); p.wait(timeout=10); print("exit", p.returncode)
