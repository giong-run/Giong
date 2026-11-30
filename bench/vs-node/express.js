// GET /json, /users and /users/:id on Express.
'use strict';
const express = require('express');
const { user, users, KEEP_ALIVE_MS, port } = require('./api');

const app = express();
app.get('/json', (req, res) => res.json({ message: 'Hello, World!' }));
app.get('/users', (req, res) => res.json(users()));
app.get('/users/:id', (req, res) => res.json(user(Number(req.params.id))));
const server = app.listen(port, '127.0.0.1');
server.keepAliveTimeout = KEEP_ALIVE_MS;
