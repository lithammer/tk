drop trigger items_no_escape_from_done;

create table mutations_new (
    sequence integer primary key,
    mutation_type text not null check(mutation_type in (
        'update_ticket','update_epic',
        'set_item_status',
        'set_ticket_priority','set_ticket_effort',
        'set_ticket_container','clear_ticket_container',
        'add_dependency','remove_dependency',
        'promote_ticket','promote_epic'
    )),
    item_id text not null,
    item_class text not null check(item_class in ('ticket','epic')),
    payload_json text not null check(json_valid(payload_json)),
    state text not null check(state in (
        'pending','failed','applying','skipped','cancelled','abandoned','applied'
    )),
    failure_json text check(failure_json is null or json_valid(failure_json)),
    created_at text not null,
    state_changed_at text not null,
    promotion_operation_id text,
    withdrawn_target_display_value text check (
        withdrawn_target_display_value is null
        or (
            state in ('cancelled', 'abandoned')
            and length(withdrawn_target_display_value) > 0
            and not (withdrawn_target_display_value glob '*[^A-Za-z0-9._/:#-]*')
        )
    ),
    foreign key (item_id, item_class) references items(id, item_class),
    check (
        (state in ('pending','applied') and failure_json is null)
        or
        (state = 'failed' and failure_json is not null)
        or
        (
            state = 'skipped'
            and mutation_type not in ('promote_ticket','promote_epic')
        )
        or
        (state = 'cancelled')
        or
        (
            state in ('applying','abandoned')
            and (
                (mutation_type = 'promote_ticket' and item_class = 'ticket')
                or
                (mutation_type = 'promote_epic' and item_class = 'epic')
            )
        )
    )
) strict;

-- tk never queued the retired External Blocker Mutations. Copy every row so
-- the new CHECK rejects any such row and the migration rolls back.
insert into mutations_new (
    sequence, mutation_type, item_id, item_class, payload_json, state,
    failure_json, created_at, state_changed_at, promotion_operation_id,
    withdrawn_target_display_value
)
select sequence, mutation_type, item_id, item_class, payload_json, state,
       failure_json, created_at, state_changed_at, promotion_operation_id,
       withdrawn_target_display_value
from mutations;

drop table mutations;
alter table mutations_new rename to mutations;

create index mutations_state_idx on mutations(state, sequence);
create index mutations_promotion_operation_idx on mutations(promotion_operation_id)
where promotion_operation_id is not null;

create trigger items_no_escape_from_done before update of status on items
for each row when old.status = 'done' and new.status != 'done'
  and not (
      old.origin = 'local'
      and new.origin = 'backend'
      and exists (
          select 1
            from former_backend_identities f
           where f.item_id = new.id
             and f.backend_kind = new.backend_kind
             and f.backend_key = new.backend_key
      )
  )
  and not (
      exists (
          select 1
            from mutations m
           where m.item_id = new.id
             and m.item_class = new.item_class
             and m.mutation_type = 'set_item_status'
             and m.state = 'failed'
             and json_extract(m.payload_json, '$.status') = 'done'
      )
  )
begin
    select raise(abort, 'cannot leave done state');
end;

create table external_blockers_new (
    item_id text not null references items(id) on delete restrict,
    id text not null,
    reason text not null check(length(reason) > 0),
    created_at text not null,
    resolved_at text,
    primary key (item_id, id)
) strict, without rowid;

insert into external_blockers_new (item_id, id, reason, created_at, resolved_at)
select item_id, id, reason, created_at, resolved_at
from external_blockers;

drop table external_blockers;
alter table external_blockers_new rename to external_blockers;

create index external_blockers_unresolved_idx on external_blockers(item_id) where resolved_at is null;
