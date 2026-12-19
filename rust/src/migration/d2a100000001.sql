CREATE TABLE ApiSession (
    id VARCHAR(36) PRIMARY KEY,
    user_id USER_ID_TYPE NOT NULL,
    expires BIGINT NOT NULL,
    revoked BOOL NOT NULL,
    INDEX ix_ApiSession_user_id (user_id),
    FOREIGN KEY (user_id) REFERENCES `User`(id)
);
CREATE TABLE RefreshGrant (
    digest VARCHAR(64) PRIMARY KEY,
    session_id VARCHAR(36) NOT NULL,
    used BOOL NOT NULL,
    INDEX ix_RefreshGrant_session_id (session_id),
    FOREIGN KEY (session_id) REFERENCES ApiSession(id)
);
CREATE TABLE RateBucket (
    id VARCHAR(64) PRIMARY KEY,
    hits INT NOT NULL,
    expires BIGINT NOT NULL,
    INDEX ix_RateBucket_expires (expires)
);
