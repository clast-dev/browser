FROM debian:trixie-slim
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends sway grim wl-clipboard gcc libc6-dev libwayland-dev libwayland-bin libxkbcommon-dev libxkbcommon-x11-0 libfontconfig1 libx11-data mesa-vulkan-drivers libvulkan1 fonts-dejavu-core fonts-noto-cjk python3 dbus dbus-x11 fcitx5 fcitx5-pinyin fcitx5-chinese-addons fcitx5-mozc procps ca-certificates zenity locales && rm -rf /var/lib/apt/lists/* && sed -i 's/# en_US.UTF-8/en_US.UTF-8/' /etc/locale.gen && locale-gen
COPY virtual-pointer.c *.xml /b/
RUN cd /b && P=wlr-virtual-pointer-unstable-v1 && K=virtual-keyboard-unstable-v1 && for m in client-header private-code; do e=$( [ $m = client-header ] && echo h || echo c ); wayland-scanner $m $P.xml wlr-pointer.$e; wayland-scanner $m $K.xml virtual-keyboard.$e; done && sed 's/wlr-pointer.h/wlr-pointer.h/' -i virtual-pointer.c && cc -O2 -I. virtual-pointer.c wlr-pointer.c virtual-keyboard.c -o /usr/local/bin/virtual-pointer -lwayland-client -lxkbcommon
RUN useradd -m tester
USER tester
ENV LANG=en_US.UTF-8
