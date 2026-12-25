-- Demo data for the registry screenshots (docs/architecture/09-testing.md).
-- Run with the CockroachDB SQL CLI against a disposable database:
--   cockroach sql --insecure --database=demo < scripts/demo-data.sql
-- Do not run this in the SQL editor or any client that continues after an error.
-- Creates the schema `shop`: tables with foreign keys (ER diagram), a view and a
-- materialized view, an enum, functions and a procedure (routines), and enough
-- rows to paginate and to give EXPLAIN real estimates.
-- CREATE SCHEMA must be the first SQL statement. If `shop` already exists,
-- the CLI stops at that error before any of the fixture statements run.

\set errexit true
CREATE SCHEMA shop;

CREATE TYPE shop.order_status AS ENUM ('pending', 'paid', 'shipped', 'cancelled');

CREATE TABLE shop.customers (
  id INT8 PRIMARY KEY DEFAULT unique_rowid(),
  email STRING NOT NULL,
  name STRING NOT NULL,
  country STRING,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE INDEX customers_email_key (email),
  INDEX customers_country_idx (country)
);
COMMENT ON TABLE shop.customers IS 'People who buy things';
COMMENT ON COLUMN shop.customers.email IS 'Login email, unique';

CREATE TABLE shop.products (
  id INT8 PRIMARY KEY DEFAULT unique_rowid(),
  sku STRING NOT NULL UNIQUE,
  title STRING NOT NULL,
  price DECIMAL(10,2) NOT NULL,
  tags STRING[],
  attrs JSONB
);

CREATE TABLE shop.orders (
  id INT8 PRIMARY KEY DEFAULT unique_rowid(),
  customer_id INT8 NOT NULL REFERENCES shop.customers (id) ON DELETE CASCADE,
  status shop.order_status NOT NULL DEFAULT 'pending',
  placed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  INDEX orders_customer_idx (customer_id)
);

CREATE TABLE shop.order_items (
  order_id INT8 NOT NULL REFERENCES shop.orders (id) ON DELETE CASCADE,
  product_id INT8 NOT NULL REFERENCES shop.products (id),
  quantity INT4 NOT NULL CHECK (quantity > 0),
  PRIMARY KEY (order_id, product_id)
);

INSERT INTO shop.customers (id, email, name, country)
SELECT g, 'user' || g || '@example.com', 'Customer ' || g,
       (ARRAY['US','DE','FR','IN','JP','BR'])[1 + g % 6]
FROM generate_series(1, 2000) AS g;

INSERT INTO shop.products (id, sku, title, price, tags, attrs)
SELECT g, 'SKU-' || lpad(g::STRING, 5, '0'), 'Product ' || g, (5 + g % 95) + 0.99,
       ARRAY['tag' || (g % 5), 'group' || (g % 3)],
       jsonb_build_object('weight_g', 100 + g % 900, 'color', (ARRAY['red','green','blue'])[1 + g % 3])
FROM generate_series(1, 300) AS g;

INSERT INTO shop.orders (id, customer_id, status, placed_at)
SELECT g, 1 + g % 2000,
       (ARRAY['pending','paid','shipped','cancelled'])[1 + g % 4]::shop.order_status,
       now() - (g % 365) * INTERVAL '1 day'
FROM generate_series(1, 6000) AS g;

INSERT INTO shop.order_items (order_id, product_id, quantity)
SELECT o, 1 + (o * k) % 300, 1 + (o + k) % 5
FROM generate_series(1, 6000) AS o, generate_series(1, 3) AS k
ON CONFLICT DO NOTHING;

CREATE VIEW shop.paid_orders AS
  SELECT o.id, c.name, c.country, o.placed_at
  FROM shop.orders o JOIN shop.customers c ON c.id = o.customer_id
  WHERE o.status IN ('paid', 'shipped');

CREATE MATERIALIZED VIEW shop.revenue_by_country AS
  SELECT c.country, count(DISTINCT o.id) AS orders, sum(i.quantity * p.price) AS revenue
  FROM shop.orders o
  JOIN shop.customers c ON c.id = o.customer_id
  JOIN shop.order_items i ON i.order_id = o.id
  JOIN shop.products p ON p.id = i.product_id
  GROUP BY c.country;

CREATE FUNCTION shop.order_total(p_order_id INT8) RETURNS DECIMAL LANGUAGE SQL AS $$
  SELECT coalesce(sum(i.quantity * p.price), 0)
  FROM shop.order_items i JOIN shop.products p ON p.id = i.product_id
  WHERE i.order_id = p_order_id
$$;

CREATE FUNCTION shop.add_tax(amount DECIMAL, rate DECIMAL) RETURNS DECIMAL LANGUAGE SQL AS $$
  SELECT round(amount * (1 + rate), 2)
$$;

CREATE FUNCTION shop.add_tax(amount DECIMAL) RETURNS DECIMAL LANGUAGE SQL AS $$
  SELECT round(amount * 1.2, 2)
$$;

CREATE PROCEDURE shop.cancel_order(IN p_order_id INT8) LANGUAGE SQL AS $$
  UPDATE shop.orders SET status = 'cancelled' WHERE id = p_order_id
$$;

CREATE STATISTICS demo_customers FROM shop.customers;
CREATE STATISTICS demo_orders FROM shop.orders;
CREATE STATISTICS demo_items FROM shop.order_items;
CREATE STATISTICS demo_products FROM shop.products;
