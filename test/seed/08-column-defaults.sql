-- Column defaults, ON UPDATE, column and table comments, and a generated
-- column: what a copy needs beyond names and types. Without the defaults an
-- insert that leaves `status` out fails on the copy.
USE production;

CREATE TABLE column_defaults (
    id INT UNSIGNED NOT NULL AUTO_INCREMENT COMMENT 'Row id',
    status SMALLINT UNSIGNED NOT NULL DEFAULT '0' COMMENT 'Status, it''s `0` by default',
    label VARCHAR(32) NOT NULL DEFAULT 'none',
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    doubled INT GENERATED ALWAYS AS (status * 2) VIRTUAL,
    PRIMARY KEY (id)
) ENGINE=InnoDB COMMENT='Defaults, comments and a generated column';

INSERT INTO column_defaults (status, label) VALUES (1, 'one'), (2, 'two');

-- A composite primary key in another order than its columns.
CREATE TABLE key_order (
    a INT NOT NULL,
    b INT NOT NULL,
    PRIMARY KEY (b, a)
) ENGINE=InnoDB;

INSERT INTO key_order VALUES (1, 2), (2, 1);
