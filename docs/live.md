# Live view

The page "Live" is for people with `audit.read` or `admin`. It shows how the server is doing, who is connected, who uses it the most and what is wrong. `get_load` and `get_usage` give the same to programs.

## 1. What is measured

One thread looks every 5 seconds. It keeps the samples of the last hour, and a value for each minute of the last day, in memory only.

| Field | What | From |
|---|---|---|
| `upload`, `download` | File data to and from people's computers, in bytes per second | counted by Trove |
| `requests`, `answer_ms` | Requests per second, and how long an ordinary one takes | counted by Trove |
| `database` | How much of the time the database was being written to, in percent | counted by Trove |
| `cpu`, `own_cpu` | Processor use in percent, by all programs and by Trove | `/proc/stat`, `/proc/self/stat` |
| `memory` | Memory in use in percent, by the machine, or by the container if that is fuller | `/proc/meminfo`, cgroup |
| `disk`, `disk_name` | How much of the time the busiest disk had something to do, or one that is at its limit. Only disks that hold Trove's files, if Linux says which those are; on Unraid's shares it does not, so all count | `/proc/diskstats` |
| `disk_read`, `disk_write` | All disks and all programs, in bytes per second | `/proc/diskstats` |
| `network`, `link` | Received and sent by all programs, and how full the port is. Null in most containers | `/proc/net/dev` |
| `refused`, `waiting` | Connections that found no place, and uploads that wait for memory | counted by Trove |

A figure that cannot be had is null, and nothing is concluded from it.

`get_load` returns `now` (the last sample), `minute` (the average of the last minute), `history` if asked for, and `devices`: those seen in the last 2 minutes, with what each moves, how many changes are `pending`, how many `issues` it has, and folders it has `stopped` syncing. Calls are not logged, because an open page makes one every 5 seconds.

## 2. At its limit

`level` is `ok`, `busy` or `full`, by the average of the last minute. If it is `full`, `strains` lists what is at its limit, the likeliest cause first, each with a `title` and a `text` that says what it means and what helps.

| Kind | When |
|---|---|
| `memory` | 97% in use, or 85% while more than 2 MB per second are moved to and from the swap space |
| `disk` | A disk was busy 90% of the time in three of four samples. One without moving parts must also take 30 ms or more for a request, because it can do many at once |
| `processor` | 90% in use, or Trove uses 90% of what its container may use |
| `database` | Written to 90% of the time |
| `network` | The port is 90% full |
| `connections` | Computers were turned away |
| `queue` | Uploads had to wait for memory all the time |

For the disk and the processor, the text also says whether Trove or other programs use most of it. `doing` names what Trove does by itself, such as the nightly backup. After 2 hours at the limit it becomes the problem `server_full` ([alerts.md](alerts.md#1-problems)).

## 3. Who uses how much

The table `usage` holds bytes sent and received and the number of changed files, by hour and key, for 31 days. It is written at most once a minute. A crash loses at most that minute, which is good enough for a comparison. Changes made directly on the server's disk count for the key `key_server`.

`get_usage` takes `hours` and `key_id`. It returns `items` by key, the largest first, the `total`, and a `timeline`: by the hour for up to 48 hours, otherwise in steps of 24 hours that end now. `counted_since` is later than asked for if counting began later.
