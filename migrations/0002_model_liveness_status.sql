-- Migration: 0002_model_liveness_status.sql
-- 全量模型定时探活状态表（多副本共享，探活仅记录可观测状态，永不自动删除模型）

CREATE TABLE IF NOT EXISTS model_liveness_status (
    provider VARCHAR(64) NOT NULL,
    model VARCHAR(128) NOT NULL,
    status VARCHAR(16) NOT NULL DEFAULT 'unknown',
    last_probed_at TIMESTAMP WITH TIME ZONE,
    last_live_traffic_at TIMESTAMP WITH TIME ZONE,
    last_ok_at TIMESTAMP WITH TIME ZONE,
    last_latency_ms BIGINT,
    last_http_status INTEGER,
    last_error_code VARCHAR(64),
    last_error_message VARCHAR(256),
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    updated_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT NOW(),
    PRIMARY KEY (provider, model)
);

CREATE INDEX IF NOT EXISTS idx_model_liveness_status_state
    ON model_liveness_status(status, updated_at DESC);

GRANT ALL PRIVILEGES ON TABLE model_liveness_status TO ponyllm_lock;
