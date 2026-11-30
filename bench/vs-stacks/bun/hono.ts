// GET /json, /users and /users/:id on Hono, served by Bun.
import { Hono } from "hono";
import { user, users, port, idleTimeout } from "./data.ts";

const app = new Hono();
app.get("/json", (c) => c.json({ message: "Hello, World!" }));
app.get("/users", (c) => c.json(users()));
app.get("/users/:id", (c) => c.json(user(Number(c.req.param("id")))));
Bun.serve({ hostname: "127.0.0.1", port, idleTimeout, fetch: app.fetch });
