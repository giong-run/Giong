package run.giong.bench;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RestController;

/** GET /json, /users and /users/{id} on Spring Boot, the same JSON as bench/giong-web. */
@SpringBootApplication
@RestController
public class App {
    public record User(int id, String name, String email, boolean active, double score) {}

    static User user(int i) {
        return new User(i, "User " + i, "user" + i + "@example.com", i % 2 == 0, i * 1.5);
    }

    @GetMapping("/json")
    public Map<String, String> hello() {
        return Map.of("message", "Hello, World!");
    }

    @GetMapping("/users")
    public List<User> users() {
        List<User> list = new ArrayList<>(100);
        for (int i = 0; i < 100; i++) list.add(user(i));
        return list;
    }

    @GetMapping("/users/{id}")
    public User one(@PathVariable int id) {
        return user(id);
    }

    public static void main(String[] args) {
        SpringApplication.run(App.class, args);
    }
}
