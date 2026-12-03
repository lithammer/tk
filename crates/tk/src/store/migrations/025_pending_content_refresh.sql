alter table items add column content_refresh_pending integer not null default 0
    check (content_refresh_pending = 0 or (content_refresh_pending = 1 and origin = 'backend'));
