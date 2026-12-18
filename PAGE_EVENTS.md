# Chromium page events

Run this fork as both the MCP server and the relay. Use a paired Chromium
extension tab that Browse opened or the user lent. For a long-lived agent tab,
pass `keepOpen: true` when creating it (extension 0.1.2 or newer). Firefox,
direct transports and read-only tabs are unsupported.

## Subscribe once per document

For DOM events, supply the event name and optionally a CSS selector. The listener
uses capture on `document` and matches the target or a matching ancestor.
It emits only `{type: "click"}` in this example, never input values or text:

```js
const { subscriptionId, cursor } = await tools.browse.subscribe({
  tab, event: "click", selector: ".confirm", ttlSeconds: 900
})
```

For custom logic, provide a synchronous `expression` instead. It runs once in a
private top-frame world. Return a cleanup function. The page can influence the
DOM and dispatch events, so treat emitted data as untrusted input.

```js
const watch = await tools.browse.subscribe({
  tab, once: true, ttlSeconds: 600,
  expression: `({ emit }) => {
    const observer = new MutationObserver(() => {
      if (document.querySelector("[data-ready]")) emit({ ready: true })
    })
    observer.observe(document.body, { childList: true, subtree: true })
    return () => observer.disconnect()
  }`
})
```

## Delivery and lifecycle

Keep `subscriptionId` private. It lets a client of the same authorized relay read
events and cancel the listener. For MCP Events (2026-07-28), open `events/stream`
with `arguments: { subscriptionId }`, an optional top-level `cursor`, and one
of the following `name` values per stream:

| Name | Payload | When |
| --- | --- | --- |
| `page.event` | `{subscriptionId, tab, data}` | Page code calls `emit(data)`. |
| `subscription.invalidated` | `{subscriptionId, tab, reason}` | Full navigation, crash, debugger loss, dropped CDP stream, or previous relay epoch. |
| `subscription.closed` | `{subscriptionId, tab, reason}` | Tab closed or released, explicit unsubscribe, expiration, or one-shot completion. |

The relay owns the live listener. Closing an MCP client or stream leaves it
running. Reconnect using the same ID and the last delivered cursor. Without a
cursor the relay replays matching events still in its shared 256-entry memory
buffer. Save a separate cursor per stream. No event data or setup source is
written to the tab registry. Only the relay generates lifecycle messages.

A relay restart loses the live subscriptions and buffer. On reconnection the
new relay recognizes the old epoch in the ID and reports `relay-restarted` on
`subscription.invalidated` (`tab` is null unless supplied as a filter). The
consumer must inspect the document and explicitly subscribe again. The relay
never reinstalls a listener automatically. Cleanup is best effort if Chromium
detaches or the relay crashes. Use `tools.browse.unsubscribe({subscriptionId})`
to cancel an active listener before leaving.

For hosts supporting background commands, `browse wait-page <subscriptionId>
<cursor>` waits on the relay in up to 25-second slices, without reevaluating
the page. It prints `{event, truncated}` or `{ended:true}`. Resume with
`event.cursor`. Never interpolate page data into shell commands or prompts.

TTL is 1–86400 seconds (default 900). At most 32 listeners per relay.
Events over 4096 UTF-8 bytes or within 250 ms of the previous emission are
dropped. Emit only minimal signals; payloads are not redacted.

## Verification

Run `python rust/script/page-events-smoke.py /path/to/browse` against a paired
test relay. The test uses a disposable blank tab, replaces the MCP process,
checks setup ran once, and verifies DOM delivery, replay, cancellation, one-shot
completion, expiration, navigation and closure.
