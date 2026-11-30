// GET /json, /users and /users/{id} on Go's net/http, the same JSON as
// bench/giong-web.
package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"strconv"
)

type user struct {
	ID     int     `json:"id"`
	Name   string  `json:"name"`
	Email  string  `json:"email"`
	Active bool    `json:"active"`
	Score  float64 `json:"score"`
}

func mk(i int) user {
	return user{i, fmt.Sprintf("User %d", i), fmt.Sprintf("user%d@example.com", i), i%2 == 0, float64(i) * 1.5}
}

func send(w http.ResponseWriter, v any) {
	w.Header().Set("Content-Type", "application/json")
	json.NewEncoder(w).Encode(v)
}

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /json", func(w http.ResponseWriter, r *http.Request) {
		send(w, map[string]string{"message": "Hello, World!"})
	})
	mux.HandleFunc("GET /users", func(w http.ResponseWriter, r *http.Request) {
		list := make([]user, 100)
		for i := range list {
			list[i] = mk(i)
		}
		send(w, list)
	})
	mux.HandleFunc("GET /users/{id}", func(w http.ResponseWriter, r *http.Request) {
		id, err := strconv.Atoi(r.PathValue("id"))
		if err != nil {
			http.Error(w, "bad id", http.StatusBadRequest)
			return
		}
		send(w, mk(id))
	})
	port := os.Getenv("PORT")
	if port == "" {
		port = "3041"
	}
	panic(http.ListenAndServe("127.0.0.1:"+port, mux))
}
