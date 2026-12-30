FROM archlinux:latest
RUN pacman -Syu --noconfirm --needed hyprland sway mesa vulkan-intel pipewire alsa-lib fontconfig freetype2 libxkbcommon wayland ttf-dejavu python dbus libpulse which grim wtype gcc pkgconf && setcap -r /usr/bin/sway; true
COPY xdg_shell_version.c /tmp/
RUN gcc -shared -fPIC -o /usr/lib/xdg_shell_version.so /tmp/xdg_shell_version.c -ldl
