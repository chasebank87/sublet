## Context

A disconnected disk looks like deleted folders. Deletion depends on file times, folder identity and process checks, so all of them must work on the disk.

## Decisions

### 1. Records stay home
Records, locks and settings stay in the sublet folder. A space has only leased folders and its own trash, so moving to the trash stays on one disk. A lease stores its space's ID.

### 2. A disk is there only with its ID
Sublet writes a random ID to the space and checks it, with a 10 second limit, before using or deleting anything. A missing folder is believed only while the ID can be read. An ordinary folder or another disk at the same path therefore changes nothing.

### 3. New folders choose, old ones stay
A new lease takes the first space that can be written, is below its limit and has 1 GB free. A renewal keeps its folder even above the limit, because moving would lose a build and free nothing at once. It moves only when the disk is not available or has less than 1 GB free, and then not to a disk that is as full. A lease in the sublet folder stays there, because that is the last choice. A lease never moves back by itself, so that paths do not alternate.

### 4. What was left behind
When a lease moves, a separate record keeps track of the old folder, which is due after an hour without use. It is written before the lease's own record changes. It is ignored while the lease uses that space, so a crash between the two cannot shorten a lease. Leasing the same name there again takes the folder back.

### 5. A soft limit
macOS has no folder quotas. Used space is measured when a new folder is leased and the space has a limit, outside the lock.

### 6. APFS or Mac OS Extended only
exFAT and network folders lack reliable identity and times.

### 7. Update only what is there
`setup --update` writes only rules between its markers and skills that nobody changed. It asks nothing, because adding them was confirmed.

### 8. Disks fail at any time
Moving a folder to a space's trash is flushed to the disk before its record is removed. A deletion counts once the folder is in the trash. If the disk goes away during the final removal, the freed size is zero and the next cleanup finishes it. Reads of a space have time limits, and a disk that does not respond comes after the sublet folder in cleanup. `space remove` needs an empty, connected space unless it is told to forget it.

## Risks / Trade-offs

- Scheduled cleanup may need permission for removable disks. Until then it keeps folders and status shows why.
- A sandboxed agent that cannot write to a space uses the next one, and a shared lease moves there.
- A disk removed while a file is being deleted leaves the rest in its trash, which is emptied later.
