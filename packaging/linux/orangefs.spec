%global upstream_version 2.11.0~rc1
# Disable debuginfo/debugsource subpackages so the release set stays small.
%global debug_package %{nil}

Name:           orangefs
Version:        2.11.0~rc1
Release:        1%{?dist}
Summary:        OrangeFS parallel file system
License:        LGPL-2.1-only
URL:            https://www.orangefs.org/
Source0:        orangefs-%{upstream_version}.tar.gz

BuildRequires:  gcc, make, bison, flex, perl
BuildRequires:  openssl-devel, libattr-devel, zlib-devel
BuildRequires:  lmdb-devel
BuildRequires:  cargo, rust
BuildRequires:  systemd-rpm-macros

Requires:       %{name}-server = %{version}-%{release}
Requires:       %{name}-client = %{version}-%{release}
Recommends:     %{name}-keyd = %{version}-%{release}
Recommends:     %{name}-s3-gateway = %{version}-%{release}
# The metapackage is arch-specific on purpose: BuildArch noarch on the main
# package made every subpackage noarch, and rpmbuild then rejected the binaries.

%description
OrangeFS is a parallel file system for Linux. This metapackage installs the
OrangeFS server and client packages and recommends the OrangeFS key service
(orangefs-keyd), which manages keys for client-side encryption, and the
OrangeFS S3 gateway (orangefs-s3-gateway).

%package server
Summary:        OrangeFS server
Requires:       %{name}-libs%{?_isa} = %{version}-%{release}
Requires:       perl(Term::ReadLine), perl(Getopt::Long), perl(Math::BigInt), perl(FindBin)

%description server
The OrangeFS server daemon (pvfs2-server) and server administration tools.

%package client
Summary:        OrangeFS client and administration tools
Requires:       %{name}-libs%{?_isa} = %{version}-%{release}

%description client
The OrangeFS userspace client (pvfs2-client and pvfs2-client-core) for the
kernel client, the mount helpers, and the OrangeFS administration tools
(pvfs2-ls, pvfs2-mkdir, pvfs2-enc and others). The kernel client itself is
the orangefs module shipped with the Linux kernel; the legacy module source
from this tree is included under /usr/share/orangefs/kernel-module-src for
reference.

%package libs
Summary:        OrangeFS client libraries

%description libs
Shared client libraries for OrangeFS (libpvfs2 and liborangefs).

%package devel
Summary:        Development files for OrangeFS clients
Requires:       %{name}-libs%{?_isa} = %{version}-%{release}

%description devel
Header files and unversioned library symlinks for building applications
against the OrangeFS client libraries.

%package keyd
Summary:        OrangeFS key service for client-side encryption
Requires:       openssl-libs
%{?systemd_requires}

%description keyd
ofs-keyd, the OrangeFS key service that wraps and unwraps data encryption
keys for OFSENC1 client-side encryption, and the ofs-key-cli administration
tool. The systemd unit is installed disabled; configure
/etc/orangefs/keyd/keyd.toml and the service certificates before enabling it.

%prep
%setup -q -n orangefs-%{upstream_version}

%build
./prepare
./configure --prefix=%{_prefix} --sysconfdir=%{_sysconfdir} \
    --libdir=%{_libdir} --mandir=%{_mandir} \
    --disable-karma --enable-shared --with-db-backend=lmdb --enable-security=key
make -j%(nproc)
make -C key-service/keydb OFS=%{_builddir}/orangefs-%{upstream_version} BACKEND=lmdb
cd key-service
cargo build --release --locked -p ofs-keyd -p ofs-key-cli
cd ..
cd s3-gateway
OFS_PREFIX=%{_builddir}/orangefs-%{upstream_version} cargo build --release --locked
cd ..

%install
make install DESTDIR=%{buildroot}
rm -rf %{buildroot}%{_prefix}/etc
install -d %{buildroot}%{_sbindir} %{buildroot}%{_bindir}
install -m 755 key-service/target/release/ofs-keyd %{buildroot}%{_sbindir}/ofs-keyd
install -m 755 key-service/target/release/ofs-key-cli %{buildroot}%{_bindir}/ofs-key-cli
install -m 755 key-service/keydb/pvfs2-keydb %{buildroot}%{_sbindir}/pvfs2-keydb
install -d %{buildroot}/var/lib/ofs-keyd
install -d %{buildroot}%{_unitdir}
install -m 644 packaging/linux/ofs-keyd.service %{buildroot}%{_unitdir}/ofs-keyd.service
install -d %{buildroot}%{_sysconfdir}/orangefs/keyd
install -m 644 packaging/linux/keyd.toml.sample %{buildroot}%{_sysconfdir}/orangefs/keyd/keyd.toml.sample
install -m 644 packaging/linux/identity.map.sample %{buildroot}%{_sysconfdir}/orangefs/keyd/identity.map.sample
install -m 644 packaging/linux/policy.txt.sample %{buildroot}%{_sysconfdir}/orangefs/keyd/policy.txt.sample
install -d %{buildroot}%{_datadir}/orangefs/kernel-module-src
cp -a src/kernel/linux-2.6/. %{buildroot}%{_datadir}/orangefs/kernel-module-src/
install -m 755 src/apps/kernel/linux/mount_pvfs2.sh %{buildroot}%{_sbindir}/mount.pvfs2
install -m 755 src/apps/kernel/linux/umount_pvfs2.sh %{buildroot}%{_sbindir}/umount.pvfs2
install -m 755 s3-gateway/target/release/ofs-s3-gw %{buildroot}%{_sbindir}/ofs-s3-gw
# Drop the build-tree RPATH baked in by s3-gateway/build.rs; libpvfs2 is in the default library path.
python3 packaging/linux/remove-rpath.py %{buildroot}%{_sbindir}/ofs-s3-gw
install -m 644 packaging/linux/ofs-s3-gw.service %{buildroot}%{_unitdir}/ofs-s3-gw.service
install -d %{buildroot}%{_sysconfdir}/orangefs/s3-gateway
install -m 644 packaging/linux/s3-gateway.toml.sample %{buildroot}%{_sysconfdir}/orangefs/s3-gateway/gateway.toml.sample
install -d %{buildroot}/var/lib/ofs-s3-gw
install -d %{buildroot}%{_docdir}/orangefs-s3-gateway
install -m 644 s3-gateway/README.md %{buildroot}%{_docdir}/orangefs-s3-gateway/
install -d %{buildroot}%{_docdir}/orangefs-keyd
install -m 644 doc/key-service-design.md %{buildroot}%{_docdir}/orangefs-keyd/

%pre keyd
getent group ofs-keyd >/dev/null || groupadd -r ofs-keyd
getent passwd ofs-keyd >/dev/null || \
    useradd -r -g ofs-keyd -d /var/lib/ofs-keyd -s /sbin/nologin \
    -c "OrangeFS key service" ofs-keyd
exit 0

%post keyd
%systemd_post ofs-keyd.service

%preun keyd
%systemd_preun ofs-keyd.service

%postun keyd
%systemd_postun_with_restart ofs-keyd.service

%package s3-gateway
Summary:        OrangeFS S3 gateway
Requires:       %{name}-libs%{?_isa} = %{version}-%{release}
%{?systemd_requires}

%description s3-gateway
ofs-s3-gw, the OrangeFS S3/HTTP gateway, which serves objects stored as
normal files in an OrangeFS file system with federated, short-lived
credentials. The systemd unit is installed disabled; configure
/etc/orangefs/s3-gateway/gateway.toml, /etc/pvfs2tab and the gateway key
files before enabling it.

%pre s3-gateway
getent group ofs-s3-gw >/dev/null || groupadd -r ofs-s3-gw
getent passwd ofs-s3-gw >/dev/null ||     useradd -r -g ofs-s3-gw -d /var/lib/ofs-s3-gw -s /sbin/nologin     -c "OrangeFS S3 gateway" ofs-s3-gw
exit 0

%post s3-gateway
%systemd_post ofs-s3-gw.service

%preun s3-gateway
%systemd_preun ofs-s3-gw.service

%postun s3-gateway
%systemd_postun_with_restart ofs-s3-gw.service

%post libs -p /sbin/ldconfig
%postun libs -p /sbin/ldconfig

%files
# metapackage

%files server
%license COPYING
%{_sbindir}/pvfs2-server
%{_bindir}/pvfs2-genconfig
%{_bindir}/pvfs2-fsck
%{_bindir}/pvfs2-mkspace
%{_bindir}/pvfs2-validate
%{_bindir}/pvfs2-fs-dump
%{_bindir}/pvfs2-check-server
%{_sbindir}/pvfs2-start-all
%{_sbindir}/pvfs2-stop-all
%{_mandir}/man1/pvfs2-server.1*
%{_mandir}/man1/pvfs2-genconfig.1*
%{_mandir}/man1/pvfs2-fsck.1*
%{_mandir}/man1/pvfs2-mkspace.1*
%{_mandir}/man1/pvfs2-validate.1*
%{_mandir}/man1/pvfs2-fs-dump.1*
%{_mandir}/man1/pvfs2-check-server.1*
%{_mandir}/man1/pvfs2-start-all.1*
%{_mandir}/man1/pvfs2-stop-all.1*
%{_mandir}/man5/pvfs2.conf.5*

%files client
%license COPYING
%{_sbindir}/pvfs2-client
%{_sbindir}/pvfs2-client-core
%{_sbindir}/mount.pvfs2
%{_sbindir}/umount.pvfs2
%{_bindir}/pvfs2-chmod
%{_bindir}/pvfs2-chown
%{_bindir}/pvfs2-cp
%{_bindir}/pvfs2-drop-caches
%{_bindir}/pvfs2-enc
%{_bindir}/pvfs2-gencred
%{_bindir}/pvfs2-get-uid
%{_bindir}/pvfs2-getmattr
%{_bindir}/pvfs2-ln
%{_bindir}/pvfs2-ls
%{_bindir}/pvfs2-lsplus
%{_bindir}/pvfs2-mkdir
%{_bindir}/pvfs2-perf-mon-example
%{_bindir}/pvfs2-perf-mon-snmp
%{_bindir}/pvfs2-perror
%{_bindir}/pvfs2-ping
%{_bindir}/pvfs2-remove-object
%{_bindir}/pvfs2-set-debugmask
%{_bindir}/pvfs2-set-eventmask
%{_bindir}/pvfs2-set-mode
%{_bindir}/pvfs2-set-perf-history
%{_bindir}/pvfs2-set-perf-interval
%{_bindir}/pvfs2-set-sync
%{_bindir}/pvfs2-set-turn-off-timeouts
%{_bindir}/pvfs2-setmattr
%{_bindir}/pvfs2-showcoll
%{_bindir}/pvfs2-stat
%{_bindir}/pvfs2-statfs
%{_bindir}/pvfs2-touch
%{_bindir}/pvfs2-viewdist
%{_bindir}/pvfs2-write
%{_bindir}/pvfs2-xattr
%{_bindir}/.pvfs2-genconfig-key
%{_mandir}/man1/pvfs2-client*.1*
%{_mandir}/man1/pvfs2-ls*.1*
%{_mandir}/man1/pvfs2-mkdir.1*
%{_mandir}/man1/pvfs2-cp.1*
%{_mandir}/man1/pvfs2-chmod.1*
%{_mandir}/man1/pvfs2-chown.1*
%{_mandir}/man1/pvfs2-stat.1*
%{_mandir}/man1/pvfs2-statfs.1*
%{_mandir}/man1/pvfs2-touch.1*
%{_mandir}/man1/pvfs2-ln.1*
%{_mandir}/man1/pvfs2-ping.1*
%{_mandir}/man1/pvfs2-xattr.1*
%{_mandir}/man1/pvfs2-config.1*
%{_mandir}/man1/pvfs2.1*
%{_mandir}/man1/getmattr.1*
%{_mandir}/man1/setmattr.1*
%{_mandir}/man1/pvfs2-drop-caches.1*
%{_mandir}/man1/pvfs2-get-uid.1*
%{_mandir}/man1/pvfs2-getmattr.1*
%{_mandir}/man1/pvfs2-setmattr.1*
%{_mandir}/man1/pvfs2-perror.1*
%{_mandir}/man1/pvfs2-remove-object.1*
%{_mandir}/man1/pvfs2-rm.1*
%{_mandir}/man1/pvfs2-set-*.1*
%{_mandir}/man1/pvfs2-showcoll.1*
%{_mandir}/man1/pvfs2-viewdist.1*
%{_mandir}/man1/pvfs2-write.1*
%{_mandir}/man1/pvfs2-perf-mon-*.1*
%{_mandir}/man5/pvfs2tab.5*
%{_datadir}/orangefs/kernel-module-src/

%files libs
%license COPYING
%{_libdir}/libpvfs2.so.*
%{_libdir}/liborangefs.so.*

%files devel
%{_includedir}/*.h
%{_libdir}/libpvfs2.so
%{_libdir}/liborangefs.so
%{_bindir}/pvfs2-config

%files keyd
%license COPYING
%{_sbindir}/ofs-keyd
%{_sbindir}/pvfs2-keydb
%{_bindir}/ofs-key-cli
%{_unitdir}/ofs-keyd.service
%dir %{_sysconfdir}/orangefs
%dir %{_sysconfdir}/orangefs/keyd
%config(noreplace) %{_sysconfdir}/orangefs/keyd/keyd.toml.sample
%config(noreplace) %{_sysconfdir}/orangefs/keyd/identity.map.sample
%config(noreplace) %{_sysconfdir}/orangefs/keyd/policy.txt.sample
%attr(0750,ofs-keyd,ofs-keyd) %dir /var/lib/ofs-keyd
%{_docdir}/orangefs-keyd/

%files s3-gateway
%license COPYING
%{_sbindir}/ofs-s3-gw
%{_unitdir}/ofs-s3-gw.service
%dir %{_sysconfdir}/orangefs
%dir %{_sysconfdir}/orangefs/s3-gateway
%config(noreplace) %{_sysconfdir}/orangefs/s3-gateway/gateway.toml.sample
%attr(0750,ofs-s3-gw,ofs-s3-gw) %dir /var/lib/ofs-s3-gw
%{_docdir}/orangefs-s3-gateway/

%changelog
* Tue Dec 29 2026 OrangeFS packaging <packaging@orangefs.invalid> - 2.11.0~rc1-1
- OrangeFS 2.11.0 release candidate 1 packages.
