# Puts what inside.sh has built into a package. Which libraries it needs, rpm finds out by itself.
%global debug_package %{nil}
%global _build_id_links none
%global __os_install_post %{nil}
%global _binary_payload w19.zstdio

Name: starport
Version: %{version}
Release: 1
Summary: Files on other computers
License: GPL-3.0-only
URL: https://starport.dangeredwolf.com
Vendor: dangeredwolf
# Without these, there are no drives, no settings from ~/.ssh/config, and nobody to ask who the user is.
Recommends: fuse3
Recommends: openssh-clients
Recommends: polkit

%description
Browse and transfer files on servers, over SFTP, FTP, FTPS, WebDAV, NFS, S3 and
SMB. Servers are also network drives in the file manager.

%install
cp -a %{contents}/. %{buildroot}

%files
%license /usr/share/licenses/starport/LICENSE
/usr/bin/starport-gtk
/usr/share/applications/com.dangeredwolf.starport.desktop
/usr/share/icons/hicolor/scalable/apps/com.dangeredwolf.starport.svg
/usr/share/metainfo/com.dangeredwolf.starport.metainfo.xml
/usr/share/polkit-1/actions/com.dangeredwolf.starport.policy
%if %{with_repository}
%config(noreplace) /etc/yum.repos.d/starport.repo
%endif
