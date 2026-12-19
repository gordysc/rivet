-- Backfill empty bot member titles from each app's description, capped to the 120-character
-- member title limit without overwriting titles that are already set.

update members
   set title = left(apps.description, 120)
  from apps
 where members.id = apps.bot_member_id
   and members.is_bot
   and members.title = ''
   and apps.description <> '';
