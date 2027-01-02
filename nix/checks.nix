# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# The server (its tests run in the build), its NixOS module in a VM, and the
# licenses. Clippy is in packages.nix.
{ self, ... }:
{
  perSystem =
    {
      pkgs,
      lib,
      config,
      ...
    }:
    {
      checks = {
        inherit (config.packages) play-by-play;

        # Every file has an SPDX license and copyright (https://reuse.software).
        reuse = pkgs.runCommand "play-by-play-reuse-lint" { nativeBuildInputs = [ pkgs.reuse ]; } ''
          cd ${self}
          reuse lint
          touch $out
        '';
      }
      // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # The sandboxed service on real files, made with ffmpeg.
        module = pkgs.testers.runNixOSTest {
          name = "play-by-play";
          nodes.machine = {
            imports = [ self.nixosModules.default ];
            environment.systemPackages = [ pkgs.ffmpeg-headless ];
            users.groups.media = { };
            systemd.tmpfiles.rules = [ "d /srv/Books 2770 root media" ];
            services.play-by-play = {
              enable = true;
              libraries.books = "/srv/Books";
              uploads = "books";
              socketActivation = true;
              watchdogSec = 10;
              extraGroups = [ "media" ];
              users = {
                chris.admin = true;
                anna = { };
              };
            };
          };
          testScript = ''
            import json

            def api(path, *options):
                return json.loads(machine.succeed(
                    f"curl -sf localhost:8490/api/v1{path} -H 'Authorization: Bearer {token}'"
                    f" -H 'Content-Type: application/json' {' '.join(options)}"
                ))

            # The first connection starts it.
            machine.wait_for_unit("play-by-play.socket")
            machine.fail("systemctl is-active play-by-play.service")
            machine.succeed("curl -sf localhost:8490/health")
            machine.wait_for_unit("play-by-play.service")
            print(machine.succeed("systemd-analyze security --no-pager --threshold=15 play-by-play.service"))
            machine.fail("curl -sf localhost:8490/api/v1/books")
            token = machine.succeed("pbp add-device phone --user chris").strip()

            # Only root and the group can read it.
            machine.succeed(
                "mkdir -m 2770 '/srv/Books/Jane Austen'",
                "ffmpeg -loglevel error -f lavfi -i sine=d=90 -metadata album=Emma"
                " '/srv/Books/Jane Austen/emma.m4b'",
                "chmod 640 '/srv/Books/Jane Austen/emma.m4b'",
                "pbp scan",
            )
            machine.wait_until_succeeds("pbp books | grep Emma")
            book = api("/books")[0]["id"]
            place = api(f"/books/{book}/progress", "-X PUT", "-d '{\"audio\": 30}'")
            assert place["accepted"], place
            machine.succeed(
                f"curl -sf -r 0-9 localhost:8490/api/v1/books/{book}/audio/0"
                f" -H 'Authorization: Bearer {token}' | wc -c | grep -qx 10"
            )

            # Moved by root, still readable, and the place is kept.
            machine.succeed("pbp organize --apply")
            machine.succeed("test -f /srv/Books/Emma/Emma.m4b")
            # Nobody is refused meanwhile, and systemd hears how it's going.
            machine.succeed("systemctl restart play-by-play.service & curl -sf localhost:8490/health; wait")
            machine.wait_for_unit("play-by-play.service")
            machine.wait_until_succeeds("systemctl status play-by-play.service | grep 'Status: \"1 books'")
            machine.wait_until_succeeds("pbp status | grep 'Last scanned'")
            assert api(f"/books/{book}")["progress"]["audio"] == 30
            assert "Couldn't" not in machine.succeed("pbp status")

            # Added by the server, for everyone in the group.
            machine.succeed("ffmpeg -loglevel error -f lavfi -i sine=d=5 -metadata album=Persuasion /tmp/p.mp3")
            size = machine.succeed("stat -c %s /tmp/p.mp3").strip()
            request = json.dumps({"files": [{"name": "p.mp3", "size": int(size)}]})
            upload = api("/uploads", "-X POST", f"-d '{request}'")["id"]
            api(f"/uploads/{upload}/files/0", "-X PUT", "-T /tmp/p.mp3")
            assert api(f"/uploads/{upload}/finish", "-X POST")["details"]["title"] == "Persuasion"
            owner = machine.succeed("stat -c '%G %a' /srv/Books/Persuasion/Persuasion.mp3").split()
            assert owner == ["media", "660"], owner
            machine.succeed("test -g /srv/Books/Persuasion")
            machine.fail("test -e /srv/Books/.play-by-play")

            # A link in the library leads nowhere, for the server and for root.
            machine.succeed("ln -s /etc '/srv/Books/Northanger Abbey'")
            machine.succeed("ffmpeg -loglevel error -f lavfi -i sine=d=5 -metadata album='Northanger Abbey' /srv/Books/n.mp3")
            machine.succeed("pbp scan")
            machine.wait_until_succeeds("pbp books | grep Northanger")
            machine.fail("pbp organize --apply")
            machine.succeed("test -f /srv/Books/n.mp3", "test ! -e '/etc/Northanger Abbey.mp3'")

            # One that hangs is restarted.
            before = machine.succeed("systemctl show -P MainPID play-by-play.service").strip()
            machine.succeed(f"kill -STOP {before}")
            machine.wait_until_succeeds(
                f"curl -sf -m 2 localhost:8490/health && test $(systemctl show -P MainPID play-by-play.service) != {before}"
            )
            machine.succeed("journalctl -u play-by-play.service | grep -i watchdog")
            machine.succeed("journalctl -t pbpd -p info | grep 'listening on'")

            machine.succeed("systemctl start play-by-play-backup.service")
            machine.succeed("ls /var/lib/private/play-by-play/backups/*.db")
            # Nobody else can use the control socket.
            machine.fail("runuser -u nobody -- pbp status")
          '';
        };
      };
    };
}
