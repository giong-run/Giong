"""delay.py <port> <to port> <seconds>: forwards 127.0.0.1:<port>, each
byte that much later, in both directions."""

import asyncio
import sys

PORT, TO, DELAY = int(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3])


async def pipe(reader, writer):
    queue, now = asyncio.Queue(), asyncio.get_running_loop().time

    async def send():
        while True:
            due, data = await queue.get()
            await asyncio.sleep(max(due - now(), 0))
            if not data:
                return writer.close()
            writer.write(data)
            await writer.drain()

    sender = asyncio.create_task(send())
    data = b"x"
    while data:
        try:
            data = await reader.read(1 << 20)
        except OSError:
            data = b""
        queue.put_nowait((now() + DELAY, data))
    await asyncio.gather(sender, return_exceptions=True)


async def accept(reader, writer):
    there = await asyncio.open_connection("127.0.0.1", TO, limit=1 << 22)
    await asyncio.gather(pipe(reader, there[1]), pipe(there[0], writer))


async def main():
    server = await asyncio.start_server(accept, "127.0.0.1", PORT, limit=1 << 22)
    await server.serve_forever()


asyncio.run(main())
