# Стенд

Значения — в `.env` по образцу `.env.example`. Уровень проверки: на virtax ничего из этого не запускалось; без стенда
проверяет `just check-deploy`.

## Первый день

1. `just first-day` — узлы: ssh, `sudo` без пароля, systemd; на воркерах ядро 6.17+ и `/dev/kvm`. На воркерах GCP
   ещё выставить `net.ipv4.conf.all.rp_filter = 2`.
2. `just secrets`.
3. `just install base --dry-run`, затем `just install base`. Ключи кластера появятся в `.virtax-state/`: сохранить,
   без них повторный `up` невозможен. Ключ API из `.virtax-state/api-key` и адрес — в `.env`.
4. `vx cluster version` — должна быть 0.1.18.
5. Когда есть образы (`just images`): `just virtax-secrets`, `just ctrl`, `just install full`. Последнее перезапускает
   control-узлы и освобождает воркеры: делать не во время демо, на одном сервере сначала остановить машины.
