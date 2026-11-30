"""GET /json, /users and /users/{id} on FastAPI, the same JSON as
bench/giong-web. Run with uvicorn (bench/vs-stacks.sh)."""
from fastapi import FastAPI

app = FastAPI()


def user(i: int) -> dict:
    return {
        "id": i,
        "name": f"User {i}",
        "email": f"user{i}@example.com",
        "active": i % 2 == 0,
        "score": i * 1.5,
    }


@app.get("/json")
async def hello():
    return {"message": "Hello, World!"}


@app.get("/users")
async def users():
    return [user(i) for i in range(100)]


@app.get("/users/{id}")
async def one_user(id: int):
    return user(id)
