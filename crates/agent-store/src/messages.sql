-- Each original model message owns a stable payload ID. A fork inserts
-- only a reference and a new ordering key, including forks of forks.
CREATE INDEX IF NOT EXISTS journal_payload_refs ON event_journal(payload_id)
    WHERE payload_id IS NOT NULL;

CREATE TRIGGER IF NOT EXISTS store_model_payload AFTER INSERT ON event_journal
WHEN NEW.model_ordinal IS NOT NULL AND NEW.payload_id IS NULL
BEGIN
    INSERT INTO model_payloads(id,body) VALUES(NEW.id,NEW.payload_json);
    UPDATE event_journal SET payload_id=NEW.id,payload_json='{}' WHERE id=NEW.id;
END;

CREATE TRIGGER IF NOT EXISTS release_model_payload AFTER DELETE ON event_journal
WHEN OLD.payload_id IS NOT NULL
BEGIN
    DELETE FROM model_payloads WHERE id=OLD.payload_id
        AND NOT EXISTS(SELECT 1 FROM event_journal WHERE payload_id=OLD.payload_id);
END;

CREATE VIEW IF NOT EXISTS journal_contents AS
SELECT j.id,j.session_id,j.run_id,j.run_seq,j.model_ordinal,j.type,j.schema_version,j.flags,
       coalesce(p.body,j.payload_json) AS payload_json,j.created_at
FROM event_journal j LEFT JOIN model_payloads p ON p.id=j.payload_id;
