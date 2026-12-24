# Машина эксперимента 2, demo и AC-4, AC-6…AC-8: Redis, Postgres, sshd и vim. Секретов в образе нет.
FROM ubuntu:24.04
# Пакеты при установке сами делают ключи хоста ssh, TLS-ключ и базу: всё это убираем в том же слое.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        openssh-server postgresql redis-server vim \
    && rm -rf /var/lib/apt/lists/* /etc/ssh/ssh_host_* /var/lib/postgresql/16/main /etc/postgresql/16/main \
        /etc/ssl/private/ssl-cert-snakeoil.key /etc/ssl/certs/ssl-cert-snakeoil.pem \
    && printf '%s\n' 'PasswordAuthentication no' 'KbdInteractiveAuthentication no' \
        'PermitRootLogin prohibit-password' 'UsePAM no' 'UseDNS no' >/etc/ssh/sshd_config.d/lazarus.conf
COPY --chmod=755 start.sh /start.sh
CMD ["/start.sh"]
