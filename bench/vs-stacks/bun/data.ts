// The data behind the routes, the same JSON as bench/giong-web.
export const user = (i: number) => ({
  id: i,
  name: `User ${i}`,
  email: `user${i}@example.com`,
  active: i % 2 === 0,
  score: i * 1.5,
});
export const users = () => Array.from({ length: 100 }, (_, i) => user(i));
export const port = Number(process.env.PORT || 3051);
// Idle keep-alive connections stay open 60 s, as giong-http's default
// idle_timeout; Bun's default is 10 s.
export const idleTimeout = 60;
