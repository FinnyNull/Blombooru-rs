# Updating the Blombooru app directory

Use this when replacing the application/build files with a new package.
Persistent `data/` and `media/` directories are not touched.

## 1. Stop the services

```bash
systemctl --user stop blombooru.service
systemctl --user stop blombooru-build.service
```

## 2. Back up `.env`

Store the backup outside `app/`, because the cleanup command deletes everything
inside `app/`.

```bash
cp /srv/blombooru/app/.env \
   /srv/blombooru/blombooru.env.backup
```

## 3. Delete the old application files

**Warning:** this deletes everything inside `app/`, but not `data/` or `media/`.

```bash
find /srv/blombooru/app/ -mindepth 1 -delete
```

## 4. Copy the new package

Copy the **contents** of the new `dist/blombooru` folder into:

```text
/srv/blombooru/app/
```

Do not copy the `blombooru` folder itself as a nested directory.

## 5. Restore configuration and reinstall

```bash
cp /srv/blombooru/blombooru.env.backup \
   /srv/blombooru/app/.env
rm /srv/blombooru/blombooru.env.backup

cd /srv/blombooru/app
sh install-quadlet.sh
```

The installer rebuilds the image, starts the container, and keeps using the
existing `data/` and `media/` directories.
