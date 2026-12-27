# Машина эксперимента 2, demo и AC-4, AC-6…AC-8: Redis, Postgres, sshd и vim. Секретов в образе нет.
FROM ubuntu:24.04 AS base
# Пакеты при установке сами делают ключи хоста ssh, TLS-ключ и базу: всё это убираем в том же слое.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        openssh-server postgresql redis-server vim \
    && rm -rf /var/lib/apt/lists/* /etc/ssh/ssh_host_* /var/lib/postgresql/16/main /etc/postgresql/16/main \
        /etc/ssl/private/ssl-cert-snakeoil.key /etc/ssl/certs/ssl-cert-snakeoil.pem \
    && printf '%s\n' 'PasswordAuthentication no' 'KbdInteractiveAuthentication no' \
        'PermitRootLogin prohibit-password' 'UsePAM no' 'UseDNS no' >/etc/ssh/sshd_config.d/lazarus.conf
COPY --chmod=755 start.sh /start.sh

# Машина не пишет на диск после старта (ADR-0023): /etc, /root и /var/log — ссылки в /run, сами каталоги — рядом.
# /etc ведёт в сам /run: до /start.sh virtax-init кладёт туда hosts и resolv.conf, ссылка на каталог, которого в пустом
# /run ещё нет, — отказ (File exists). Отдельная стадия: переименовать /etc на месте мешают точки монтирования.
FROM ubuntu:24.04 AS pack
COPY --from=base / /rootfs/
RUN cd /rootfs \
    && mv etc etc.disk && ln -s /run etc \
    && mv root root.disk && ln -s /run/root root \
    && mv var/log var/log.disk && ln -s /run/log var/log

FROM scratch
COPY --from=pack /rootfs/ /
ENV PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
CMD ["/start.sh"]
