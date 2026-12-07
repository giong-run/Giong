// Bun's WebSocket (uWebSockets underneath): /echo echoes, /sub subscribes
// to the broadcast, every message on /pub goes to every subscriber with
// Bun's own publish (uWebSockets' pub/sub).
const port = Number(process.argv[2] || 9103);
// SPLIT=1: chat messages get the time the server handled them in bytes
// 8..16 (wall-clock ns), for `loadgen chat` to split the latency.
const split = !!process.env.SPLIT;
function stamp(msg) {
  const b = new Uint8Array(msg);
  const ns = BigInt(Math.round((performance.timeOrigin + performance.now()) * 1000)) * 1000n;
  new DataView(b.buffer, b.byteOffset, b.byteLength).setBigUint64(8, ns, true);
  return b;
}
const server = Bun.serve({
  port,
  hostname: "127.0.0.1",
  fetch(req, server) {
    const path = new URL(req.url).pathname;
    if (server.upgrade(req, { data: { path } })) return;
    return new Response("not a websocket", { status: 400 });
  },
  websocket: {
    maxPayloadLength: 16 * 1024 * 1024,
    idleTimeout: 120,
    perMessageDeflate: false,
    open(ws) {
      if (ws.data.path === "/sub") ws.subscribe("all");
      if (ws.data.path === "/chat") ws.subscribe("room");
    },
    message(ws, msg) {
      if (ws.data.path === "/pub") server.publish("all", msg);
      else if (ws.data.path === "/chat") server.publish("room", split ? stamp(msg) : msg);
      else ws.send(msg);
    },
  },
});
