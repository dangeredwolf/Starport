# Prepares the folder and the passwords for apache.conf, and starts the server.
set -eu
mkdir -p /srv/dav/top/files
htpasswd -bc /srv/dav/basic alice wonderland
hash=$(printf alice:files:wonderland | md5sum | cut -d " " -f 1)
echo "alice:files:$hash" > /srv/dav/digest
chown -R www-data /srv/dav
exec apache2 -D FOREGROUND -f /etc/starport/apache.conf
