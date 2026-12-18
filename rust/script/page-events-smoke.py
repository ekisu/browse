"""Run against a paired Chromium relay built from this branch. Opens and closes one empty tab."""

import json
import selectors
import subprocess
import sys
import time

proc = subprocess.Popen(
    [sys.argv[1], "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0
)
meta = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {
        "extensions": {"io.modelcontextprotocol/events": {}}
    },
    "io.modelcontextprotocol/clientInfo": {"name": "opencode", "version": "test"},
}
seq = 0
pending = []
selector = selectors.DefaultSelector()
selector.register(proc.stdout, selectors.EVENT_READ)


def read():
    assert selector.select(8), "MCP timeout"
    return json.loads(proc.stdout.readline())


def request(method, **args):
    global seq
    seq += 1
    msg = {
        "jsonrpc": "2.0",
        "id": seq,
        "method": method,
        "params": dict(args, _meta=meta),
    }
    proc.stdin.write((json.dumps(msg) + "\n").encode())
    while True:
        m = read()
        if m.get("id") == seq or (
            method == "events/stream"
            and m.get("method") == "notifications/events/active"
        ):
            assert "error" not in m, m
            return m.get("result", m.get("params"))
        pending.append(m)


def tool(name, **args):
    result = request("tools/call", name=name, arguments=args)
    assert not result.get("isError"), result
    if name in ("snapshot", "wait_for"):
        return result
    return json.loads(result["content"][0]["text"])


def receive():
    m = pending.pop(0) if pending else read()
    assert m.get("method") == "notifications/events/event", m
    return m["params"]["data"]


tab = None
try:
    request("server/discover")
    assert "page.event" in [e["name"] for e in request("events/list")["events"]]
    tab = tool("tabs", action="new", url="about:blank")["tab"]
    tool("snapshot", tab=tab)
    watch = tool(
        "subscribe",
        tab=tab,
        ttlSeconds=60,
        expression="""({emit})=>{
        const f=()=>emit({kind:'ready'})
        document.addEventListener('test-ready',f)
        const o=new MutationObserver(()=>emit({kind:'changed'}))
        o.observe(document.body,{attributes:true})
        return ()=>{o.disconnect();document.removeEventListener('test-ready',f); document.body.dataset.cleaned='yes'}
    }""",
    )
    print("installed", flush=True)
    sid = watch["subscriptionId"]
    tool(
        "eval",
        tab=tab,
        world="main",
        expression="document.dispatchEvent(new CustomEvent('test-ready'))",
    )
    request(
        "events/stream",
        name="page.event",
        arguments={"subscriptionId": sid},
        cursor=watch["cursor"],
    )
    assert receive() == {"subscriptionId": sid, "tab": tab, "data": {"kind": "ready"}}
    print("replay OK", flush=True)
    time.sleep(0.35)
    tool("eval", tab=tab, expression="document.body.dataset.test='1'")
    assert receive()["data"] == {"kind": "changed"}
    print("live event OK", flush=True)
    assert tool("unsubscribe", subscriptionId=sid)["stopped"]
    assert tool("eval", tab=tab, expression="document.body.dataset.cleaned") == "yes"
    assert not tool("unsubscribe", subscriptionId=sid)["stopped"]
    print("cleanup OK", flush=True)
    once = tool(
        "subscribe",
        tab=tab,
        ttlSeconds=30,
        once=True,
        expression="({emit})=>{emit({ok:true})}",
    )

    def wait_page(watch, cursor=None):
        out = subprocess.check_output(
            [
                sys.argv[1],
                "wait-page",
                watch["subscriptionId"],
                cursor or watch["cursor"],
            ],
            timeout=8,
        )
        return json.loads(out)

    delivered = wait_page(once)["event"]
    assert delivered["data"]["data"] == {"ok": True}
    assert wait_page(once, delivered["cursor"]) == {"ended": True}
    short = tool(
        "subscribe",
        tab=tab,
        ttlSeconds=1,
        expression="()=>()=>{document.body.dataset.expired='yes'}",
    )
    assert wait_page(short) == {"ended": True}
    tool("wait_for", tab=tab, selector="body[data-expired=yes]", timeout=2000)
    print("one-shot, cursor and TTL OK")
finally:
    if tab is not None:
        tool("tabs", action="close", tab=tab)
    proc.stdin.close()
    proc.wait(timeout=5)
