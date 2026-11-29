# Task tracker backup

The Forgejo forge is the only live copy of the task tracker. Two layers protect it.

## What each layer protects

The API export (`export.py`) writes one JSON file. It covers tasks, comments, labels, milestones, dependencies, and attachments on tasks. It does not cover the git repository, users, tokens, or board state. It does not cover attachments on comments.

The dump (`forgejo dump`, run by the systemd timer) covers everything: the database, the repositories, users, tokens, and attachments.

## Run the export by hand

    python3 scripts/factory/backup/export.py ~/backups/tracker
    python3 scripts/factory/backup/verify.py ~/backups/tracker/tracker-YYYYMMDD-HHMMSS.json

The export creates the directory with mode 700 and the file with mode 600. It keeps the newest 30 files. `verify.py` reads the live forge and exits non-zero, naming each mismatch, if the file differs from it.

## Install the daily dump

The owner runs these commands. Nothing installs them automatically.

    sudo install -m 644 scripts/factory/backup/forgejo-dump.service /etc/systemd/system/
    sudo install -m 644 scripts/factory/backup/forgejo-dump.timer /etc/systemd/system/
    sudo systemctl daemon-reload
    sudo systemctl enable --now forgejo-dump.timer
    sudo systemctl start forgejo-dump.service
    ls -l /var/backups/forgejo

The last two commands run one dump at once to prove it works. The service keeps the newest 14 dumps.

## Restore

The JSON export has no automated restore yet. A script that replays it through the API would be needed, and that script does not exist. To restore everything, unpack a dump: stop Forgejo, restore the database and repositories from the archive, and start Forgejo. A restore test on a scratch instance has not been done.
