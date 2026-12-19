CREATE TABLE AppProperty (`key` VARCHAR(64) PRIMARY KEY, `value` JSON NOT NULL);
INSERT INTO AppProperty (`key`, `value`) VALUES
    ('currencies', '["EUR", "USD", "GBP"]'),
    ('record_kinds', '["category", "expense", "bill", "debt", "person"]');
