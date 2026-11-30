// GET /json, /users and /users/:id on Bun.serve with its built-in routes.
import { user, users, port, idleTimeout } from "./data.ts";

Bun.serve({
  hostname: "127.0.0.1",
  port,
  idleTimeout,
  routes: {
    "/json": () => Response.json({ message: "Hello, World!" }),
    "/users": () => Response.json(users()),
    "/users/:id": (req) => Response.json(user(Number(req.params.id))),
  },
  fetch: () => new Response("not found", { status: 404 }),
});
