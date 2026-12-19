CREATE TABLE ExpenseCategory (
    id INT AUTO_INCREMENT PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    sortOrder INT
);
CREATE TABLE Season (
    id INT AUTO_INCREMENT PRIMARY KEY,
    year INT NOT NULL,
    month INT NOT NULL,
    CONSTRAINT uq_season_year_month UNIQUE (year, month)
);
CREATE TABLE Expense (
    id INT AUTO_INCREMENT PRIMARY KEY,
    price FLOAT NOT NULL,
    expenseDate DATE NOT NULL,
    category INT NOT NULL,
    description VARCHAR(255),
    seasonId INT,
    FOREIGN KEY (category) REFERENCES ExpenseCategory(id) ON DELETE CASCADE,
    FOREIGN KEY (seasonId) REFERENCES Season(id) ON DELETE SET NULL
);
CREATE TABLE Importe (
    id INT AUTO_INCREMENT PRIMARY KEY,
    concept VARCHAR(255),
    importeDate DATE NOT NULL,
    amount FLOAT NOT NULL,
    balanceAfter FLOAT,
    seasonId INT NOT NULL,
    FOREIGN KEY (seasonId) REFERENCES Season(id) ON DELETE CASCADE
);
