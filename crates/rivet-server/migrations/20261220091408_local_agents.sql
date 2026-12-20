-- Owners can tell the desktop app not to serve agents on members' computers.
alter table workspaces
    add column local_agents boolean not null default true;
