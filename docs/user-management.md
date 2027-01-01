# Synapse User Management

Admin user: `@te1:localhost`

All commands use the Synapse Admin API. First get a token:

```bash
HS="http://localhost:8008"
TOKEN=$(curl -s -X POST "$HS/_matrix/client/v3/login" \
  -H "Content-Type: application/json" \
  -d '{"type":"m.login.password","user":"te1","password":"YOUR_PASSWORD"}' \
  | grep -o '"access_token":"[^"]*"' | cut -d'"' -f4)
```

## List Users

```bash
curl -s "$HS/_synapse/admin/v2/users?limit=50" \
  -H "Authorization: Bearer $TOKEN" | python3 -m json.tool
```

## Create User

```bash
curl -s -X PUT "$HS/_synapse/admin/v2/users/@newuser:localhost" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "password": "securepassword123",
    "displayname": "New User",
    "admin": false
  }'
```

## Reset Password

```bash
curl -s -X PUT "$HS/_synapse/admin/v2/users/@someuser:localhost" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"password": "newpassword123"}'
```

## Make User Admin

```bash
curl -s -X PUT "$HS/_synapse/admin/v2/users/@someuser:localhost" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"admin": true}'
```

## Deactivate User

```bash
curl -s -X POST "$HS/_synapse/admin/v1/deactivate/@someuser:localhost" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"erase": false}'
```

MatrixMedia can clean up after closed accounts. **This is off at first:** until you switch it on, somebody who closes
their account goes on paying for their subscriptions here. Set `closed_accounts.mode` to `report`, read in the log
what it would do, then set it to `on`. It needs `MM_SYNAPSE_ADMIN_TOKEN`. Then a closed account is noticed within
15 minutes, whoever closed it:

| When | What |
|---|---|
| At once | The subscriptions of this account, and those to it, renew no more. A running broadcast ends, stream keys and links stop working, recordings are hidden. |
| After 24 hours | Subscribers get a message from the bot. The personal data in MatrixMedia is removed: follows, feed, preferences, keys, and the name on what they watched (on a broadcast that is still running, once it is over). Records of payments stay, and so do the terms they accepted at sign-up, their broadcasts as entries (title, time and account), reports, and what others follow or block. |
| After 30 days | The recordings are deleted. |

If the account is opened again in time, its recordings are shown again and it can be paid again. Stream keys and
links have to be made anew. Cancelled subscriptions do not come back by themselves: a subscriber can resume theirs
until the paid month is over.

A subscription whose creator had disconnected their Stripe account cannot be stopped from here. It ends in
MatrixMedia, and the log names it: only its subscriber can cancel it with Stripe, with the link in the receipt.
With payments switched off, keep `MM_STRIPE_SECRET_KEY` set as long as subscriptions run; without it nothing can be
stopped.

| Setting | Environment variable | Default | |
|---|---|---|---|
| `closed_accounts.mode` | `MM_CLOSED_ACCOUNTS_MODE` | `off` | `off` never looks; `report` only writes to the log what would happen; `on` cleans up |
| `closed_accounts.keep_recordings_days` | `MM_CLOSED_ACCOUNTS_KEEP_RECORDINGS_DAYS` | `30` | `0`: recordings stay hidden and are never deleted |
| `closed_accounts.max_new_per_run` | `MM_CLOSED_ACCOUNTS_MAX_NEW_PER_RUN` | `10` | With more newly closed accounts at once nothing is done for any of them, and the log names them. Raise it to confirm them, and lower it again afterwards |

Once it is on, the alert `MMClosedAccountsNotChecked` says when the check has not succeeded for six hours.

## Get User Info

```bash
curl -s "$HS/_synapse/admin/v2/users/@someuser:localhost" \
  -H "Authorization: Bearer $TOKEN" | python3 -m json.tool
```

## List User's Rooms

```bash
curl -s "$HS/_synapse/admin/v1/users/@someuser:localhost/joined_rooms" \
  -H "Authorization: Bearer $TOKEN" | python3 -m json.tool
```

## List User's Devices

```bash
curl -s "$HS/_synapse/admin/v2/users/@someuser:localhost/devices" \
  -H "Authorization: Bearer $TOKEN" | python3 -m json.tool
```

## Delete User's Device (force logout)

```bash
curl -s -X DELETE "$HS/_synapse/admin/v2/users/@someuser:localhost/devices/DEVICE_ID" \
  -H "Authorization: Bearer $TOKEN"
```

## List All Rooms

```bash
curl -s "$HS/_synapse/admin/v1/rooms?limit=50" \
  -H "Authorization: Bearer $TOKEN" | python3 -m json.tool
```

## Delete Room

```bash
curl -s -X DELETE "$HS/_synapse/admin/v2/rooms/ROOM_ID" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"purge": true}'
```

## Cleanup: Delete Test Users

```bash
# Delete all tester* users (from test client sessions)
for USER in $(curl -s "$HS/_synapse/admin/v2/users?limit=100" \
  -H "Authorization: Bearer $TOKEN" | python3 -c "
import sys, json
for u in json.load(sys.stdin).get('users',[]):
    if 'tester' in u['name']:
        print(u['name'])
"); do
  echo "Deactivating $USER..."
  curl -s -X POST "$HS/_synapse/admin/v1/deactivate/$USER" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"erase": true}' > /dev/null
done
```
