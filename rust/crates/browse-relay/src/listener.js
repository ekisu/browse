(() => {
  const send = globalThis.BINDING
  let active = true, last = -Infinity, cleanup
  const timer = setTimeout(stop, TTL_MS)
  function stop() {
    if (!active) return
    active = false
    clearTimeout(timer)
    removeEventListener("pagehide", stop)
    delete globalThis.BINDING_stop
    delete globalThis.BINDING
    cleanup?.()
  }
  globalThis.BINDING_stop = stop
  addEventListener("pagehide", stop, { once: true })
  const emit = data => {
    const now = performance.now()
    if (!active || now - last < 250) return false
    const raw = JSON.stringify(data)
    if (!raw || raw.length > 4096 || new TextEncoder().encode(raw).length > 4096) return false
    last = now
    send(raw)
    if (ONCE) queueMicrotask(stop)
    return true
  }
  const result = (EXPRESSION
  )({ emit })
  if (result != null && typeof result !== "function") throw Error("Expected a cleanup function")
  cleanup = result
  return true
})()