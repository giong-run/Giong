// GET /json, /users and /users/:id on plain node:http.
'use strict';
const http = require('node:http');
const { user, users, KEEP_ALIVE_MS, port } = require('./api');

const send = (res, status, obj) => {
  const body = JSON.stringify(obj);
  res.writeHead(status, {
    'content-type': 'application/json',
    'content-length': Buffer.byteLength(body),
  });
  res.end(body);
};

const server = http.createServer((req, res) => {
  const path = req.url.split('?', 1)[0];
  if (path === '/json') return send(res, 200, { message: 'Hello, World!' });
  if (path === '/users') return send(res, 200, users());
  const m = /^\/users\/(\d+)$/.exec(path);
  if (m) return send(res, 200, user(Number(m[1])));
  send(res, 404, { error: 'not found' });
});
server.keepAliveTimeout = KEEP_ALIVE_MS;
server.listen(port, '127.0.0.1');
