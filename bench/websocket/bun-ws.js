// Bun's WebSocket (uWebSockets underneath): /echo echoes, /sub subscribes
// to the broadcast, every message on /pub goes to every subscriber with
// Bun's own publish (uWebSockets' pub/sub).
const port = Number(process.argv[2] || 9103);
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
    },
    message(ws, msg) {
      if (ws.data.path === "/pub") server.publish("all", msg);
      else ws.send(msg);
    },
  },
});
