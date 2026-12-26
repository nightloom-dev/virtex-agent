set dotenv-load

export LAZARUS_CA := env_var_or_default("LAZARUS_CA", justfile_directory() / ".lazarus-state/ca.pem")

# список команд
help:
    @just --list --unsorted

# первый день, шаг 1: узлы годятся для virtax
first-day:
    deploy/run/first-day.sh

# CA, сертификат контроллера и токены
secrets:
    deploy/secrets.sh

# virtax по шаблону: base — без сервисов lazarus, full — с ними; --dry-run — узлы не трогать
install mode="base" *flags:
    deploy/install.sh {{mode}} {{flags}}

# токен хоста в хранилище секретов virtax
virtax-secrets:
    deploy/virtax-secrets.sh

# образы lazarus-guest, lazarus-host и lazarus-demo
images:
    deploy/images/build.sh

# iptables из образа агента в сетевом namespace; сервисы lazarus-demo в контейнере
check-images:
    deploy/images/check.sh
    deploy/images/check-demo.sh

# отправить собранные образы в реестр
publish:
    deploy/images/publish.sh

# lazarus-ctrl на control-узле под systemd
ctrl:
    deploy/ctrl-unit.sh

# проверки deploy/ без стенда
check-deploy:
    deploy/test.sh

# серия из 50 отказов и контрольный прогон без Lazarus: just bench [--failures N] [--per-machine K]
bench *flags:
    exec deploy/run/bench.sh {{flags}}

# показ failover одной командой: just demo [--cut] [--wait] [--unprotected] [--fill МИБ] [--keep]
demo *flags:
    exec deploy/run/demo.sh {{flags}}

# один отказ под защищённой машиной: just chaos reboot|cut|vmm [МАШИНА] [--keep-ssh]
chaos *flags:
    exec deploy/run/chaos.sh {{flags}}

# окна для съёмки видео (docs/state/VIDEO.md)
film:
    exec deploy/run/film.sh

# сценарий приёмки на стенде: just e2e 1 (e2e/README.md)
e2e n:
    exec e2e/ac-{{n}}.sh
