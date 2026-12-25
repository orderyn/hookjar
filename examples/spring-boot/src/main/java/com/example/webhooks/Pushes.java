package com.example.webhooks;

import java.util.Map;
import java.util.TreeMap;
import org.springframework.jdbc.core.simple.JdbcClient;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Transactional;
import tools.jackson.databind.json.JsonMapper;

@Service
class Pushes {
    private final JdbcClient db;
    private final JsonMapper json;

    Pushes(JdbcClient db, JsonMapper json) {
        this.db = db;
        this.json = json;
    }

    /**
     * The same webhook can come twice. Its ID and the work are saved in one transaction, so
     * either both are there or neither.
     *
     * <p>Without rollbackFor, Spring keeps the ID after a checked exception, such as an
     * IOException. The next try would then look like a duplicate, and the work is never done.
     */
    @Transactional(rollbackFor = Exception.class)
    public void save(String id, byte[] body) {
        // The same in PostgreSQL. In MySQL, it is INSERT IGNORE.
        String sql = "INSERT INTO webhooks (id) VALUES (?) ON CONFLICT DO NOTHING";
        boolean isNew = db.sql(sql).param(id).update() == 1;
        if (!isNew) {
            return;
        }
        String repository = json.readTree(body).at("/repository/full_name").stringValue();
        db.sql("INSERT INTO pushes (repository) VALUES (?)").param(repository).update();
    }

    Map<String, Long> count() {
        Map<String, Long> counts = new TreeMap<>();
        db.sql("SELECT repository, count(*) FROM pushes GROUP BY repository")
                .query((row) -> {
                    counts.put(row.getString(1), row.getLong(2));
                });
        return counts;
    }
}
