CREATE TABLE `User` (
    id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    username VARCHAR(255) NOT NULL UNIQUE,
    password VARCHAR(255) NOT NULL,
    salt VARCHAR(64) NOT NULL,
    private_key TEXT NOT NULL,
    public_key TEXT NOT NULL,
    client_public_key TEXT,
    db_username VARCHAR(255),
    db_password VARCHAR(255)
);
CREATE TABLE RefreshToken (
    id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    jti VARCHAR(36) NOT NULL UNIQUE,
    user_id INT NOT NULL,
    expires_at DATETIME NOT NULL,
    revoked BOOL NOT NULL,
    FOREIGN KEY (user_id) REFERENCES `User`(id)
);
