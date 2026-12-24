package com.example.webhooks;

import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;

/** An app that receives GitHub webhooks through hookjar and saves each push once. */
@SpringBootApplication
public class WebhooksApplication {
    public static void main(String[] args) {
        SpringApplication.run(WebhooksApplication.class, args);
    }
}
