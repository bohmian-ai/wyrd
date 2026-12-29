-- Replace <uid> with the Service's metadata.uid from wyrd get.
SELECT result_id, execution_id, run_id, subject_card_uid, verifier_card_uid, verdict FROM bifrost.verification.executions WHERE subject_card_uid = '<uid>' AND result_id IS NOT NULL ORDER BY ended_at DESC LIMIT 20
