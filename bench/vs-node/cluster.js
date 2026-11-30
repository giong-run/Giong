// Runs one of the servers above in N processes with node:cluster, the usual
// way to use several cores with Node: `WORKERS=4 node cluster.js fastify.js`.
'use strict';
const cluster = require('node:cluster');
const path = require('node:path');
if (cluster.isPrimary) {
  const n = Number(process.env.WORKERS || 4);
  for (let i = 0; i < n; i++) cluster.fork();
} else {
  require(path.resolve(__dirname, process.argv[2]));
}
