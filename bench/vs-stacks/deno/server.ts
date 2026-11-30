// GET /json, /users and /users/:id on Deno.serve, the same JSON as
// bench/giong-web.
const user = (i: number) => ({
  id: i,
  name: `User ${i}`,
  email: `user${i}@example.com`,
  active: i % 2 === 0,
  score: i * 1.5,
});
const users = () => Array.from({ length: 100 }, (_, i) => user(i));
const one = new URLPattern({ pathname: "/users/:id" });

Deno.serve({ hostname: "127.0.0.1", port: Number(Deno.env.get("PORT") ?? 3061), onListen() {} }, (req) => {
  const path = new URL(req.url).pathname;
  if (path === "/json") return Response.json({ message: "Hello, World!" });
  if (path === "/users") return Response.json(users());
  const m = one.exec({ pathname: path });
  if (m) return Response.json(user(Number(m.pathname.groups.id)));
  return new Response("not found", { status: 404 });
});
