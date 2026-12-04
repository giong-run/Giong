// gorilla/websocket on Go's net/http: /echo echoes, /sub subscribes to the
// broadcast, every message on /pub goes to every subscriber (one prepared
// message, written by each subscriber's own goroutine).
package main

import (
	"net/http"
	"os"
	"sync"

	"github.com/gorilla/websocket"
)

var upgrader = websocket.Upgrader{
	ReadBufferSize:  4096,
	WriteBufferSize: 4096,
	CheckOrigin:     func(*http.Request) bool { return true },
}

type hub struct {
	mu   sync.Mutex
	subs map[chan *websocket.PreparedMessage]struct{}
}

func main() {
	addr := "127.0.0.1:9104"
	if len(os.Args) > 1 {
		addr = os.Args[1]
	}
	h := &hub{subs: map[chan *websocket.PreparedMessage]struct{}{}}
	http.HandleFunc("/echo", func(w http.ResponseWriter, r *http.Request) {
		c, err := upgrader.Upgrade(w, r, nil)
		if err != nil {
			return
		}
		c.SetReadLimit(16 << 20)
		defer c.Close()
		for {
			t, m, err := c.ReadMessage()
			if err != nil {
				return
			}
			if c.WriteMessage(t, m) != nil {
				return
			}
		}
	})
	http.HandleFunc("/sub", func(w http.ResponseWriter, r *http.Request) {
		c, err := upgrader.Upgrade(w, r, nil)
		if err != nil {
			return
		}
		ch := make(chan *websocket.PreparedMessage, 1024)
		h.mu.Lock()
		h.subs[ch] = struct{}{}
		h.mu.Unlock()
		go func() {
			for m := range ch {
				if c.WritePreparedMessage(m) != nil {
					return
				}
			}
		}()
		for {
			if _, _, err := c.ReadMessage(); err != nil {
				break
			}
		}
		h.mu.Lock()
		delete(h.subs, ch)
		h.mu.Unlock()
		close(ch)
		c.Close()
	})
	http.HandleFunc("/pub", func(w http.ResponseWriter, r *http.Request) {
		c, err := upgrader.Upgrade(w, r, nil)
		if err != nil {
			return
		}
		c.SetReadLimit(16 << 20)
		defer c.Close()
		for {
			t, m, err := c.ReadMessage()
			if err != nil {
				return
			}
			pm, _ := websocket.NewPreparedMessage(t, m)
			h.mu.Lock()
			for ch := range h.subs {
				select {
				case ch <- pm:
				default:
				}
			}
			h.mu.Unlock()
		}
	})
	http.ListenAndServe(addr, nil)
}
