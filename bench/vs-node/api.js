// The data behind the routes, shared by the three Node servers. The same
// shapes and values as bench/giong-web/src/main.rs.
'use strict';
const user = (i) => ({
  id: i,
  name: `User ${i}`,
  email: `user${i}@example.com`,
  active: i % 2 === 0,
  score: i * 1.5,
});
const users = () => Array.from({ length: 100 }, (_, i) => user(i));
// Idle keep-alive connections stay open 60 s, as giong-http's default
// idle_timeout. Node's own default (5 s) would close them before they are
// counted.
const KEEP_ALIVE_MS = 60_000;
module.exports = { user, users, KEEP_ALIVE_MS, port: Number(process.env.PORT || 3021) };
