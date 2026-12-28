# SSD refresh (Windows and Linux)

![The SSD refresh page during a refresh](../images/en/ssd-refresh.png)

Data written to an SSD long ago can read more slowly over time: the charge in the
memory cells weakens, and the drive has to correct errors on every read. The
**SSD refresh** section finds such files and writes them to the same disk anew.
Names, folders, contents and dates of the files do not change.

Not every disk needs it, and none needs it more often than once or twice a year.
Start with the check: it only reads. If there are no slow files, there is nothing
to do.

## How to use it

1. Open **SSD refresh**. On Windows the window must run as administrator — the
   **Restart as administrator** button does that; on Linux it takes root or a
   member of the `sudo` group.
2. Choose a volume, press **Check the read speed** and choose the mode. The
   **Quick scan** usually does: it takes a few minutes, longer on a large or slow
   disk.
3. If there are slow files, press **Refresh the slow files…**. A window with the
   warnings opens: how much will be written, how long it takes, whether there is a
   recent backup. Tick the box and press **Start the refresh**.
4. Check the volume again in a few days — see "Whether the speed lasts".

**Make a backup before the refresh.** A slow disk may be worn out.

The service does the work: the window can be closed, and a new one shows where the
work is. A refresh can be stopped at any moment and continued later from the same
place with **Continue the refresh…**, after a restart of the computer too. Stopping
does the files no harm.

## Which volumes are offered

Only volumes on **internal SSDs** (SATA and NVMe):

| System | Filesystems | How the files are refreshed |
|---|---|---|
| Windows | NTFS | the same data is written to the same place, and the SSD puts it into new cells; compressed and encrypted files and those other programs hold are moved to a new place on the same disk by Windows, the way its defragmenter does |
| Linux | ext4 | the system moves the file to a new place |
| Linux | Btrfs on one disk | whole parts of the volume are moved; snapshots and shared copies of files are kept |
| Linux | NTFS (the kernel's ntfs3 driver), exFAT, FAT32 | the same data is written to the same place, and the SSD puts it into new cells |

Hard disks (HDD) are not listed: they do not need this. External and virtual disks
are greyed out, with the reason. The boot medium has no such section.

## The check

The check reads the files straight from the disk, past the cache. It has two modes:

- **Quick scan** — files up to 4 MiB are read whole, larger ones in part: 4 MiB of
  each 32 MiB, the start and the end. Data written together ages together, so these
  parts find nearly everything. A file that is slow for certain is read no further.
- **Full scan** — all files are read whole. It also finds short slow places inside
  large files. This usually takes several times as long, and on a slow disk can take
  many hours.

Below 100 MB/s a read counts as slow; doubtful pieces are read a second time. A check
that was stopped cannot be continued, only started anew.

Keep the disk idle during the check: other programs' reads and writes spoil the
measurement.

The result shows how many files were measured, how many of them are slow and what
the disk says about itself (SMART). A click on the number of slow files opens their
list, 50 to a page, the slowest first. Files in use by other programs are counted
apart.

If SMART reports a failure, no refresh is offered: it would not help such a disk.
Make a backup and replace it.

## The volume map

The map shows the volume from its start to its end. The colour of a cell is the
most important of what lies in it:

- **Normal speed** and **Slow** — what the check found;
- **Doubtful, to be read again** — a piece that read slowly once;
- **Refreshed** — data written anew lies here;
- **Slow after the refresh too** — what was written anew read slowly as well;
- **Compressed, not checked** and **In use, not checked** — the check did not get
  there or cannot measure it.

The cells the disk works with now blink. During a check it is **Being read now**.
When files are written back to the same place it is **Reading and writing**: the two
take turns within one cell. When a file is moved, the places differ: **Being read now**
and **Being written now**. On Btrfs the place written is seen once a part of the
volume has been moved.

Under the map is the file being read, moved or checked now. On Btrfs there is no
name during a move: a part of the volume holds parts of several files.

## How the data is kept safe

- What is written to the same place is read from the disk at once and compared with
  what was there. Until then the data stays in memory too.
- Files are moved by the system, and the program compares each by its checksum
  (SHA-256) before and after. On Btrfs the filesystem itself checks the integrity.
- If they differ, the refresh stops and names the file: bring it back from a backup.
- On Windows another program opens a file that is being written a little later: the
  system has it wait until the piece is written and compared.
- Files that another program holds open for writing, and files protected from
  writing, stay as they are. The result opens their list.
- On Linux, files compressed by NTFS are neither checked nor refreshed — that can
  be done on Windows.

## Backups and other operations

- During a check or a refresh **only the jobs that involve this disk wait**: those
  that read it or keep their backups on it. Jobs of other disks run as usual. A
  waiting job says what it waits for.
- Backups on other disks can be mounted, validated, exported and deleted. A restore
  and building a boot medium wait for the end.
- Shutdown or sleep after a backup does not happen while a refresh runs.
- Files written to the same place do not make the next backup larger. Other programs
  that watch files for changes (synchronization, Windows Search) may read them again.
- To an incremental or differential backup, moved data is new data: the next backup
  grows by about its size.
- Windows may delete restore points to free space; an LVM snapshot keeps the moved
  data in itself. The window warns before the start about what the volume has.

## Whether the speed lasts

![The result of a check with the refreshed files compared](../images/en/ssd-refresh-result.png)

Right after it is written, data reads fast on almost any disk. What a refresh was
worth shows days and weeks later. So every new check of a volume compares the files
refreshed earlier: their speed **before the refresh**, **right after it** and
**now**, and how many of them are **slow again**. Under the numbers is the
conclusion:

- **the speed lasts** — the refresh helped the disk;
- **too early to tell** — some files were refreshed less than two days ago;
- **some files are slow again** — check once more in a week; "show the list" tells
  which files they are;
- **many are slow again** — the disk is most likely worn out: make a backup and
  replace it, another refresh would not help for long.

Three days after a refresh the page itself suggests a check. Files written to since
then are left out of the comparison.

Check after the refresh has ended: a new check makes the list of slow files anew,
and the earlier refresh cannot be continued any more — only a new one started, for
the files that are left.

The results of checks and refreshes are recorded in **Activity**.
