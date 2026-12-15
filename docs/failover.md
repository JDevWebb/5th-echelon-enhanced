# Failover

A network's servers all depend on its coordinator: friends across servers, the server directory the launcher browses, stats, names and updates. If the coordinator's machine goes down, every server loses those until it's back. In a **failover group**, each game server also keeps a standby coordinator, and when the coordinator is down for long enough, the next server in line takes over, with the coordinator's data as it was in its latest backup snapshot (taken every 2 hours).

## How it works

- **The coordinator's record decides where it runs.** Its name (e.g. `play.example.net`) is proxied through Cloudflare (orange cloud), so changing the record moves everyone at once: launchers and servers keep the same name and reach the new machine within seconds, whatever they cached. Each server of the group serves the name in Caddy with a Cloudflare Origin certificate, so any of them can take it.
- **Each server runs a standby** (`5th-echelon-standby`, the coordinator program as root). Every 15 seconds it reads the record through Cloudflare's API:
  - **pointing here:** it makes sure the coordinator runs here, and that the names that follow it (the admin UI's) point here too;
  - **pointing at another server:** it makes sure the coordinator *doesn't* run here, and asks for the coordinator through Cloudflare.
- **Taking over.** When Cloudflare answers for the coordinator with an error from its server (the machine is down, or Caddy or the coordinator on it), the standbys wait their turn: **3 minutes** for the first in line, **6** for the second, and so on, so they don't race. Then the standby:
  1. asks the other servers of the group (their `/api/info`) whether they still reach the coordinator. If one does, the problem is between this server and Cloudflare, and nothing happens;
  2. restores the coordinator from the latest snapshot of the server it replaces (`snapshots/NAME/coordinator` in that server's R2 bucket, read with the read-only key in `backup-peers.env` and opened with `backup.age`, with its join token and players' reports; see [backups.md](backups.md)), and starts it. What changed on the coordinator since that snapshot (up to 2 hours: new links, names, servers that joined) is lost;
  3. looks at the record once more (another server may have taken over meanwhile), and points it, and the admin UI's, here.
- **Standing down.** A server that was replaced and comes back sees the record pointing elsewhere and keeps its coordinator stopped. It doesn't take the coordinator back by itself: the data moved on without it. Moving the coordinator back is an admin's choice ([below](#moving-the-coordinator)).
- **What doesn't trigger it:** no answer from Cloudflare at all (this server's own network), an answer that isn't an error from the coordinator's server (a Cloudflare challenge, say), a server that still reaches the coordinator, and Cloudflare's API not answering. A coordinator that stops for an update is back well within 3 minutes, and the updater pauses the standby on its own machine meanwhile.

The game servers themselves keep running throughout: players in matches aren't affected, and sign-ins on each server work as before. While the coordinator is down, friends on other servers, the directory, stats across servers and new names wait (servers queue their changes and send them when it's back).

## Setting it up

Every server of the group needs 0.4.2 or newer (the standby is part of the coordinator program, and servers say in `/api/info` whether they reach the coordinator), with the API over HTTPS (the installer's default; not `--no-caddy` or `--no-https-api`): the standbys ask each other's `/api/info` over HTTPS, so nobody between the servers can change the answer.

The examples use `play.example.net` for the coordinator, `metrics.example.net` for the admin UI, and three servers `eu1`, `na1` and `oceania` (in the order they take over).

**The coordinator's name and the admin UI's must be one level below your domain** (`play.example.net`, not `play.scbl.example.net`). Both are proxied, and Cloudflare's free edge certificate covers only `example.net` and `*.example.net`: a name two levels deep fails with a TLS error before Cloudflare answers, and every launcher and server loses the coordinator. A deeper name needs Cloudflare's Advanced Certificate Manager (paid). If your coordinator already has a deeper name, set up the group under a new one-level name and move servers and players to it, rather than proxying the old one ([Moving a coordinator to a new name](#moving-a-coordinator-to-a-new-name)).

**1. Backups on every server of the group.** The standbys restore the coordinator from its snapshots, so backups must be on on the coordinator's machine, and each standby needs to read them. Set up [backups.md](backups.md) on each server, each with its own buckets, and on **every** server of the group (each is a standby):
- **the private key** that opens the backups, `/etc/5th-echelon/backup.age` (root's, mode 600; [backups.md, step 4](backups.md#4-on-the-machines-that-restore-the-private-key-and-the-other-servers-read-only-keys-you)): a standby without it can't open the coordinator's encrypted snapshots, and doesn't take over;
- **`/etc/5th-echelon/backup-peers.env`**, with a **read-only** key to each other server's R2 bucket: the coordinator may be running on any of them when this one takes over (after an earlier takeover), and it restores from the bucket of the one it replaces.

Check each from its standby before relying on it: `sudo /opt/5th-echelon/backup.sh status` (the key is "here", and the others are listed under "restores other servers from"). Leave `BACKUP_NAME` out: each server's backups are then kept under its name in the group, which is where the others look. (A group set up before 0.5.0, with one shared bucket and no encryption, keeps working; [backups.md](backups.md#upgrading-from-one-shared-bucket) has the way to move it, standbys first.)

**2. In Cloudflare:**
- **An Origin certificate** (SSL/TLS › Origin Server › Create certificate) for the coordinator's name and the admin UI's: `play.example.net, metrics.example.net`. Save the certificate and its key on each server (e.g. `/root/origin.pem` and `/root/origin.key`, root's only).
- **SSL/TLS mode: Full (strict).**
- **The coordinator's record proxied** (orange cloud), one A record, no AAAA. Do this before step 4: with the Origin certificate, Caddy refuses everything that doesn't come through Cloudflare, and the installer stops if the name doesn't answer through Cloudflare. The coordinator's current certificate (Let's Encrypt) works with Full (strict) until then.
- **An API token** (My Profile › API Tokens › Create Token › *Edit zone DNS*), for the zone only. Under *Client IP Address Filtering*, allow only the group's servers' addresses: the token can change any record in the zone. Note the **zone ID** too (the zone's Overview page).
- **Security:** keep **Bot Fight Mode** off, and no *I'm Under Attack* mode, WAF rule or security level that challenges or blocks the coordinator's name. Servers and launchers can't answer a challenge, and their requests would fail. Servers run in data centres, which Cloudflare's bot and security settings often block outright ("Sorry, you have been blocked"): from each server, `curl -sI https://play.example.net/v1/info` should answer 200. Rate limiting is the coordinator's own.

**3. `/etc/5th-echelon/standby.env` on each server**, root's only (`sudo install -m 600 /dev/null /etc/5th-echelon/standby.env`, then edit it):

```sh
CLOUDFLARE_API_TOKEN=...
CLOUDFLARE_ZONE_ID=...
```

**4. Run the installer on each server**, the coordinator's first (here eu1), with the same group on every one:

```sh
sudo bash install-server.sh \
  --coordinator-domain play.example.net \
  --coordinator-cert /root/origin.pem --coordinator-key /root/origin.key \
  --metrics-domain metrics.example.net \
  --metrics-cert /root/origin.pem --metrics-key /root/origin.key \
  --standby eu1=eu1.example.net,na1=na1.example.net,oceania=oceania.example.net
```

Each entry is a server's name in the group (its backup name) and its `--domain`; the installer finds itself in the list by its domain. Leave out `--metrics-domain` and its certificate if the admin UI shouldn't move with the coordinator. Later runs keep all of this.

On the coordinator's machine, the coordinator keeps running, and from now on the standby starts it at boot (when the record points there). On the others, the installer installs the coordinator and its Caddy site, but doesn't start it. A server that already joined the coordinator stays joined; a new one needs `--join-token` as usual.

**5. Check** on each server:

```sh
sudo /opt/5th-echelon/coordinator standby --status
```

It shows where the record points, what Cloudflare answers for the coordinator, how long this server would wait, and whether the others reach the coordinator. `journalctl -u 5th-echelon-standby` has what the standby did.

## Moving the coordinator

To move the coordinator to a server of the group (back to eu1 after it took over elsewhere, or ahead of maintenance), run on that server:

```sh
sudo /opt/5th-echelon/coordinator standby --take-over
```

It restores the coordinator from the latest snapshot of the server it runs on, starts it here, and points the records here. The other server stands down within 15 seconds. **First take a fresh snapshot there** (`sudo /opt/5th-echelon/backup.sh snapshot` on the server the coordinator runs on), or what changed since its last one (up to 2 hours) is lost. Changes made in the minute between (a friend added, a stat) can still be lost, so move it when it's quiet.

## Moving a coordinator to a new name

From 0.4.5 a coordinator answers to more than one name, and a member server moving to a new name keeps its membership: the coordinator at the address it joined has to list the new name as its own (`/v1/info`).

1. **The new name, DNS only for now**, pointing at the coordinator's machine. Run the installer there with `--coordinator-domain <new>` and `--coordinator-alias <old>`: the coordinator answers to both (players' signed requests made for either count), each with its own Caddy site.
2. **Each member server:** run the installer with `--coordinator https://<new>` and the join token (`--join-token-file`, from `--show-join-token` on the coordinator's machine). It checks the new name is the same coordinator's (by its address, or by asking at the old one), then joins again with the token and its secret, keeping its membership. Without the token it stays unjoined (0.4.6 and 0.4.7 ask for it even then).
3. **Launchers:** 0.4.5 and later move a saved community address on their own; for a network of your own, players set the new address in Settings, or a server reporting it is adopted when they have none.
4. **Then proxy it and turn failover on** as in [Setting it up](#setting-it-up) (the installer checks the name answers `/v1/info` with 200 through Cloudflare). The old name stays DNS only on the first machine and doesn't follow a takeover.
5. **When no launcher uses the old name any more**, run the installer with `--coordinator-alias -` to drop it, and remove its record.

## A drill

Stopping the coordinator alone doesn't test anything: the standby on its machine starts it again. To see a takeover, stop both on the coordinator's machine (here eu1):

```sh
sudo systemctl stop 5th-echelon-standby 5th-echelon-coordinator
```

After about 3 minutes, na1 takes over (`journalctl -u 5th-echelon-standby -f` there). Then start eu1's standby again (`sudo systemctl start 5th-echelon-standby`): it stands by. Move the coordinator back with `--take-over` on eu1.

## The matchmaking server's failover

With global matchmaking ([cutover.md](cutover.md)), every player signs in to one matchmaking
server, so it gets a standby of its own on each relay (`5th-echelon-mm-standby`, the same
program with `kind matchmaking`). Its differences from the coordinator's:

- **Its record is DNS only** (grey cloud, TTL 60 s): game traffic can't go through Cloudflare's
  proxy. A takeover reaches players within about a minute of the record moving.
- **It's asked directly** (`https://<name>/api/info`, with its own server id). No answer at all
  counts as down only while the standby still reaches the coordinator, so a relay's own network
  failing never takes it over.
- **The relays say whether they still hear from it** (`matchmaking_seen` in their `/api/info`:
  it answers each relay's report), and one that does stops a takeover.
- **Taking over** stops the relay, moves its state aside (`/var/lib/5th-echelon.own`), restores
  the matchmaking server's database **and its key files** (backup.sh sends a game server's to
  R2 with each snapshot), and starts it there: the same server to the coordinator and the
  relays, with this machine's address. Its settings are the relay's own `service.toml` with
  only the matchmaking server's identity carried over (its role, `network_relays`, its name and
  listing in the directory, friends, registration; [backups.md](backups.md#restoring) has the
  list): nothing else in a backup's settings is trusted. Rooms and matches in progress end;
  players sign in again by themselves. Among the key files is `relay-pass.key`, which signs
  the relay passes the other relays take (their `[role] ticket_key` is its public half): a
  restore whose backup lacks it warns, because the restored server would make a new key at
  start and every relay would refuse its passes until each is installed again with
  `--ticket-key` and the new key. After a takeover, check its log says *Relay passes are
  signed with the key* followed by the same key as before.
- **Each relay needs** `backup.age` and a read-only entry for the matchmaking server's bucket in
  `backup-peers.env` ([backups.md](backups.md), step 4), and the matchmaking server needs one for
  each relay's (it restores from the relay that ran it when it's moved back with `--take-over`).
- **Standing down** (when its record points elsewhere) puts the relay's own state back and starts
  the relay. The matchmaking server's original machine, coming back, stays stopped: move the
  matchmaking server back with `--take-over` there, after `backup.sh snapshot` where it runs.

Set it up with the installer on the matchmaking server and each relay:

```sh
sudo bash install-server.sh ... \
  --mm-record match.example.net \
  --mm-standby na1=na1.example.net,eu1=eu1.example.net,oceania=oceania.example.net
```

The matchmaking server first, then the relays in the order they take over. Each serves the
name as an alias, so Caddy gets its certificate wherever it points. Check with
`sudo /opt/5th-echelon/coordinator standby --config /etc/5th-echelon/mm-standby.conf --status`.

## Leaving a group

On each server: `sudo systemctl disable --now 5th-echelon-standby`, and delete `/etc/5th-echelon/standby`, `standby.conf` and `standby.env`. On the server the coordinator runs on, run the installer again: the coordinator starts at boot as before. On the others, also delete `/etc/5th-echelon/coordinator-domain` and run the installer with `--coordinator https://play.example.net`, so they only join it; the installer refuses to start a new, empty coordinator on a server that already belongs to one.
