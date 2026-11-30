// GET /json, /users and /users/:id on Fastify.
'use strict';
const { user, users, KEEP_ALIVE_MS, port } = require('./api');
const app = require('fastify')({ logger: false, keepAliveTimeout: KEEP_ALIVE_MS });

app.get('/json', async () => ({ message: 'Hello, World!' }));
app.get('/users', async () => users());
app.get('/users/:id', async (req) => user(Number(req.params.id)));
app.listen({ port, host: '127.0.0.1' });
