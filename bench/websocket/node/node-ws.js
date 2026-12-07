// Node + ws (the most used Node WebSocket server): /echo echoes, /sub
// subscribes, every message on /pub is sent to every subscriber, and every
// message on /chat to everyone in the room. Run after `npm install` here.
const { WebSocketServer } = require('ws');
const port = Number(process.argv[2] || 9104);
// SPLIT=1: chat messages get the time the server handled them in bytes
// 8..16 (wall-clock ns), for `loadgen chat` to split the latency.
const split = !!process.env.SPLIT;
const wss = new WebSocketServer({ port, host: '127.0.0.1', perMessageDeflate: false, maxPayload: 16 * 1024 * 1024, clientTracking: false });
const subs = new Set(), room = new Set();
wss.on('connection', (ws, req) => {
  const path = req.url;
  if (path === '/chat') { room.add(ws); ws.on('close', () => room.delete(ws)); }
  if (path === '/sub') { subs.add(ws); ws.on('close', () => subs.delete(ws)); }
  ws.on('message', (data, isBinary) => {
    if (path === '/pub') { for (const s of subs) s.send(data, { binary: isBinary }); }
    else if (path === '/chat') {
      if (split && data.length >= 16) {
        const ns = BigInt(Math.round((performance.timeOrigin + performance.now()) * 1000)) * 1000n;
        data.writeBigUInt64LE(ns, 8);
      }
      for (const s of room) s.send(data, { binary: isBinary });
    }
    else ws.send(data, { binary: isBinary });
  });
});
