alter table mutations add column withdrawn_target_display_value text
    check (
        withdrawn_target_display_value is null
        or (
            state in ('cancelled', 'abandoned')
            and length(withdrawn_target_display_value) > 0
            and not (withdrawn_target_display_value glob '*[^A-Za-z0-9._/:#-]*')
        )
    );

-- A withdrawn Promotion targeted a Local Item. Promotion and Re-Adopt
-- turn the local Display ID into an Alias, and Detach keeps local IDs.
-- A sole local Display ID therefore identifies the target at withdrawal.
with withdrawn_promotions as materialized (
    select sequence, item_id
      from mutations
     where state in ('cancelled', 'abandoned')
       and mutation_type in ('promote_ticket', 'promote_epic')
),
local_display_ids as materialized (
    select ids.item_id, min(ids.value) as display_value
      from items
      join item_ids ids on ids.item_id = items.id
     where items.id in (select item_id from withdrawn_promotions)
       and (items.origin = 'local' or ids.source = 'alias')
     group by ids.item_id
    having count(*) = 1
)
update mutations
   set withdrawn_target_display_value = local_display_ids.display_value
  from withdrawn_promotions
  join local_display_ids on local_display_ids.item_id = withdrawn_promotions.item_id
 where mutations.sequence = withdrawn_promotions.sequence;
