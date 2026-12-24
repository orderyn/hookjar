package com.example.webhooks;

import java.io.IOException;
import java.io.InputStream;
import java.util.Map;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestHeader;
import org.springframework.web.bind.annotation.RestController;

@RestController
class GitHubController {
    private final GitHubSignature signature;
    private final Pushes pushes;

    GitHubController(GitHubSignature signature, Pushes pushes) {
        this.signature = signature;
        this.pushes = pushes;
    }

    /**
     * GitHub signs the exact bytes, so read them from the InputStream. With @RequestBody,
     * even with a byte[], Spring changes the body of webhooks that are sent as a form.
     */
    @PostMapping("/webhooks/github")
    ResponseEntity<Void> receive(
            InputStream request,
            @RequestHeader(name = "X-Hub-Signature-256", defaultValue = "") String signed,
            @RequestHeader("X-GitHub-Event") String event,
            @RequestHeader("X-GitHub-Delivery") String id)
            throws IOException {
        byte[] body = request.readAllBytes();
        if (!signature.matches(body, signed)) {
            return ResponseEntity.status(401).build();
        }
        if (event.equals("push")) {
            pushes.save(id, body);
        }
        // Only now is all work done. After an exception above, Spring replies 500 instead,
        // and hookjar tries again later.
        return ResponseEntity.ok().build();
    }

    /** To see what this app has done. */
    @GetMapping("/pushes")
    Map<String, Long> count() {
        return pushes.count();
    }
}
