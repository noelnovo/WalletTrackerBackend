CREATE TABLE SyncClock (id INT PRIMARY KEY, revision BIGINT NOT NULL);
CREATE TABLE SyncRecord (
    id VARCHAR(36) PRIMARY KEY,
    kind VARCHAR(16) NOT NULL,
    version INT NOT NULL,
    revision BIGINT NOT NULL UNIQUE,
    deleted BOOL NOT NULL,
    payload JSON NOT NULL,
    INDEX ix_SyncRecord_kind (kind)
);
CREATE TABLE SyncReceipt (id VARCHAR(36) PRIMARY KEY, digest VARCHAR(64) NOT NULL, result JSON NOT NULL);
