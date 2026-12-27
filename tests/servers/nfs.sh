#!/bin/sh
# Shares the same folders with the NFS server of the kernel or, given "ganesha", with one that is an
# ordinary program. What comes after that is which versions of NFS to speak: "3", "4", "4.1" for nothing
# older than that, or "both". For crates/starport-core/tests/servers.rs
set -eu
server=$1 version=$2

# Kernels do not share the file systems that containers have, so these are in memory. The other one
# does not share those, and has a volume.
[ "$server" = ganesha ] || mount -t tmpfs starport /srv
mkdir -p /srv/data/inner /srv/readonly /srv/strict /srv/private /srv/kerberos
[ "$server" = ganesha ] || mount -t tmpfs starport /srv/data/inner
echo inner > /srv/data/inner/inside
echo readonly > /srv/readonly/file
mkdir -p /srv/data/links
ln -sfn ../folder/file /srv/data/links/relative
ln -sfn /srv/data/folder /srv/data/links/absolute
ln -sfn /srv/readonly/file /srv/data/links/elsewhere
ln -sfn circle /srv/data/links/circle
ln -sfn /etc/hostname /srv/data/links/outside
ln -sfn nothing /srv/data/links/broken
mkdir -p /srv/data/folder
echo linked > /srv/data/folder/file
echo secret > /srv/data/private
chmod 600 /srv/data/private
chown -hR 1000:1000 /srv/data
chown 0:0 /srv/data/private

rpcbind -w
trap 'exit 0' TERM INT
if [ "$server" = ganesha ]; then
    mkdir -p /var/run/ganesha
    # Version 4 has a tree of its own, in which shares can be anywhere.
    case $version in
        3) protocols=3 pseudo=/srv ;;
        4) protocols=4 pseudo=/srv ;;
        both) protocols=3,4 pseudo=/four ;;
    esac
    sed "s|@PROTOCOLS@|$protocols|; s|@PSEUDO@|$pseudo|g" /etc/starport/ganesha.conf > /etc/ganesha.conf
    ganesha.nfsd -F -L /dev/stdout -f /etc/ganesha.conf &
else
    mount -t nfsd nfsd /proc/fs/nfsd
    # The port numbers of clients change on their way into the container.
    cat > /etc/exports <<EOF
/srv/data       *(rw,insecure,fsid=1,no_subtree_check)
/srv/data/inner *(rw,insecure,fsid=2,no_subtree_check)
/srv/readonly   *(ro,insecure,fsid=3,no_subtree_check)
/srv/strict     *(rw,secure,fsid=4,no_subtree_check)
/srv/private    192.0.2.1(rw,insecure,fsid=5,no_subtree_check)
/srv/kerberos   *(rw,insecure,sec=krb5,fsid=6,no_subtree_check)
EOF
    case $version in
        3) versions="--nfs-version 3 --no-nfs-version 4" ;;
        4) versions="--no-nfs-version 3" ;;
        4.1) versions="--no-nfs-version 3 --no-nfs-version 4.0" ;;
    esac
    if [ "$version" != 3 ]; then
        # Remembers who had files open when the server is restarted.
        mkdir -p /run/rpc_pipefs /var/lib/nfs/nfsdcld
        mount -t rpc_pipefs starport /run/rpc_pipefs
        nfsdcld --pipefs /run/rpc_pipefs
        # What leads to the shares is shared as well, so it cannot be the container's file system either.
        mkdir /tree
        mount -t tmpfs starport /tree
        mkdir /tree/srv
        mount --rbind /srv /tree/srv
        printf '[exports]\nrootdir=/tree\n' > /etc/nfs.conf.d/starport.conf
        # It forgets clients quickly, so that the tests can see that they do not let it.
        versions="$versions --lease-time 10 --grace-time 10"
    fi
    exportfs -a
    # Not all kernels have every version, and those that they should not have must be off.
    echo "rpc.nfsd --no-udp $versions 8" > /usr/local/bin/start-nfsd
    chmod +x /usr/local/bin/start-nfsd
    # The kernel asks this what is shared, and tells clients that nothing is if there is no answer. It only
    # goes to the background once it is ready.
    rpc.mountd --port 20048
    start-nfsd
    # Otherwise it takes minutes for the container to go away.
    trap 'rpc.nfsd 0; exit 0' TERM INT
    sleep infinity &
fi
wait
