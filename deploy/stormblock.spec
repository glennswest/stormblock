# Made by deploy/build-rpm.sh, which gives VERSION, RELEASE, COMMIT and STAGE.
%global debug_package %{nil}
%global __os_install_post %{nil}
Name: stormblock
Version: %{VERSION}
Release: %{RELEASE}
Summary: Block storage engine: container images and volumes as copy-on-write clones
License: MIT
URL: https://github.com/glennswest/stormblock
VCS: git:https://github.com/glennswest/stormblock#%{COMMIT}
AutoReqProv: no
Requires: filesystem

%description
Thin copy-on-write volumes. Set up as the container storage of one machine: an
image is a sealed volume, a container's root a clone of it, a local ublk block
device. Built from commit %{COMMIT}.

%install
cp -a %{STAGE}/. %{buildroot}/

%files
%attr(0755,root,root) /usr/bin/stormblock
%dir %attr(0755,root,root) /etc/stormblock
%config(noreplace) %attr(0644,root,root) /etc/stormblock/stormblock.toml
%attr(0644,root,root) /usr/lib/systemd/system/stormblock.service
%attr(0644,root,root) /usr/lib/modules-load.d/stormblock.conf
%attr(0644,root,root) /usr/lib/sysctl.d/95-stormblock-iouring.conf
%dir %attr(0700,root,root) /var/lib/stormblock
%license /usr/share/licenses/stormblock/LICENSE
