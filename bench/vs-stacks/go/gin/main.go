// GET /json, /users and /users/:id on Gin, the same JSON as bench/giong-web.
package main

import (
	"fmt"
	"os"
	"strconv"

	"github.com/gin-gonic/gin"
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

func main() {
	gin.SetMode(gin.ReleaseMode)
	r := gin.New()
	r.GET("/json", func(c *gin.Context) { c.JSON(200, gin.H{"message": "Hello, World!"}) })
	r.GET("/users", func(c *gin.Context) {
		list := make([]user, 100)
		for i := range list {
			list[i] = mk(i)
		}
		c.JSON(200, list)
	})
	r.GET("/users/:id", func(c *gin.Context) {
		id, err := strconv.Atoi(c.Param("id"))
		if err != nil {
			c.Status(400)
			return
		}
		c.JSON(200, mk(id))
	})
	port := os.Getenv("PORT")
	if port == "" {
		port = "3042"
	}
	panic(r.Run("127.0.0.1:" + port))
}
