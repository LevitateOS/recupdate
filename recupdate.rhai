const RECIPE_API = 1;
// recupdate, system releases: the daily check, the notice at login and the check after
// an update. The release keys are not in this package: they are files of the system.
//
// PACKAGE.version and the url and sha256 of SOURCES are filled in by whoever makes a
// system or publishes an update. Recipe starts nothing to install this.
const NEEDS = #{
    outputs: #{ system: "directory" },
    network: ["github.com:443", "release-assets.githubusercontent.com:443", "objects.githubusercontent.com:443"],
    network_max_bytes: 33554432,
};

const ABOUT = #{
    kind: "system",
    part_of_system: true,
    category: "utilities",
    libc: ["glibc", "musl"],
    details: "recupdate tells you when a new release of your system is out, downloads it safely and checks it.",
    homepage: "https://github.com/LevitateOS/recupdate",
    license: "MIT OR Apache-2.0",
};

const PACKAGE = #{ name: "recupdate", version: "0.0.0", description: "System releases: check, verify and install" };

const SOURCES = #{
    glibc: #{
        url: "https://github.com/LevitateOS/prebuilt/releases/download/unfilled/recupdate-systemd.tar.gz",
        sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        strip: false,
        libc: "glibc",
    },
    musl: #{
        url: "https://github.com/LevitateOS/prebuilt/releases/download/unfilled/recupdate-openrc.tar.gz",
        sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        strip: false,
        libc: "musl",
    },
};

const FILES = [
    ["glibc/usr/bin/recupdate", "usr/bin/recupdate", 0o755],
    ["glibc/usr/lib/systemd/system/recupdate-notice.service", "usr/lib/systemd/system/recupdate-notice.service", 0o644],
    ["glibc/usr/lib/systemd/system/recupdate-notice.timer", "usr/lib/systemd/system/recupdate-notice.timer", 0o644],
    ["glibc/usr/lib/systemd/system/recupdate-after-update.service", "usr/lib/systemd/system/recupdate-after-update.service", 0o644],
    ["glibc/etc/xdg/autostart/recupdate-notify.desktop", "etc/xdg/autostart/recupdate-notify.desktop", 0o644],
    ["glibc/etc/systemd/system/timers.target.wants/", "etc/systemd/system/timers.target.wants/"],
    ["glibc/usr/lib/systemd/system/multi-user.target.wants/", "usr/lib/systemd/system/multi-user.target.wants/"],
    ["glibc/usr/share/licenses/recupdate/LICENSE-MIT", "usr/share/licenses/recupdate/LICENSE-MIT", 0o644],
    ["glibc/usr/share/licenses/recupdate/LICENSE-APACHE", "usr/share/licenses/recupdate/LICENSE-APACHE", 0o644],
    ["glibc/usr/share/licenses/recupdate/THIRD-PARTY-LICENSES.txt", "usr/share/licenses/recupdate/THIRD-PARTY-LICENSES.txt", 0o644],
    ["musl/usr/bin/recupdate", "usr/bin/recupdate", 0o755],
    ["musl/etc/periodic/hourly/recupdate-notice", "etc/periodic/hourly/recupdate-notice", 0o755],
    ["musl/etc/init.d/recupdate-after-update", "etc/init.d/recupdate-after-update", 0o755],
    ["musl/etc/xdg/autostart/recupdate-notify.desktop", "etc/xdg/autostart/recupdate-notify.desktop", 0o644],
    ["musl/etc/runlevels/default/", "etc/runlevels/default/"],
    ["musl/usr/share/licenses/recupdate/LICENSE-MIT", "usr/share/licenses/recupdate/LICENSE-MIT", 0o644],
    ["musl/usr/share/licenses/recupdate/LICENSE-APACHE", "usr/share/licenses/recupdate/LICENSE-APACHE", 0o644],
    ["musl/usr/share/licenses/recupdate/THIRD-PARTY-LICENSES.txt", "usr/share/licenses/recupdate/THIRD-PARTY-LICENSES.txt", 0o644],
];
