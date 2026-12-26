#!/usr/bin/env bash
# just chaos reboot|cut|vmm [МАШИНА] [--keep-ssh] — один отказ под уже защищённой машиной и ожидание защиты с новым term.
# Своих машин не создаёт, чужих не удаляет, в results/ не пишет. Всё на экране — по-английски (A-47).
# shellcheck disable=SC2034 # читает die
DIE_PREFIX=error # до подключения: fault_init может упасть уже там
# shellcheck source=deploy/run/unit.sh
. "$(dirname "$0")/unit.sh"
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"

usage="usage: just chaos reboot|cut|vmm [MACHINE] [--keep-ssh]"
KIND='' NAME='' KEEP_SSH=''
for arg; do
    case $arg in
        --keep-ssh) KEEP_SSH=keep-ssh ;;
        -*) die "$usage, got '$arg'" ;;
        *) if [[ -z $KIND ]]; then KIND=$arg; elif [[ -z $NAME ]]; then NAME=$arg; else die "$usage"; fi ;;
    esac
done
[[ $KIND =~ ^(reboot|cut|vmm)$ ]] || die "$usage, got '$KIND'"
[[ -z $KEEP_SSH || $KIND == cut ]] || die "--keep-ssh goes with cut only"
need LAZARUS_CTRL LAZARUS_TOKEN VIRTAX_API VIRTAX_API_KEY
need_cmd lazarus vx jq timeout

units=$(lazarus status --json) || die "the controller does not answer: just ctrl"
# Под защитой — всё, кроме FAILED; названную берём любую: про FAILED скажет ожидание.
found=$(jq -r --arg name "$NAME" '.units[] |
    select(if $name == "" then .state != "FAILED" else .unit == $name or .machine == $name or .name == $name end) |
    "\(.unit) \(.worker) \(.state)"' <<<"$units")
[[ -n $found ]] || die "no protected machine${NAME:+ \"$NAME\"}: see 'lazarus status'"
[[ $found != *$'\n'* ]] || die "several protected machines, name one of them:"$'\n'"$found"
read -r MACHINE on _ <<<"$found"
NODE=$(worker_node "$on")
fault_allowed "$NODE"
FAILED_NEXT="Start a new machine and run 'lazarus protect MACHINE --standby WORKER'."

OWNED=$(mktemp -d) # сюда faults.sh кладёт своё
trap 'rm -rf "$OWNED"' EXIT
CUT_S=0
[[ $KIND != cut ]] || CUT_S=$(($(dead_after) + 60))

within "$E2E_WAIT_S" "protection and a live standby worker" standby_ready
pool_has 100 "$(unit .standby)" # без места новая машина висела бы молча
term=$(unit .term)
if [[ -n $KEEP_SSH ]]; then
    ssh_var=LAZARUS_${NODE^^}_SSH
    need "$ssh_var"
    echo "Watch the cut-off worker hold packets:"
    echo "  ssh \$$ssh_var 'sudo tail -f /var/lib/virtax/services/host/lazarus-host/log' | grep locked"
fi
echo "$MACHINE is protected on $on. Failure: $KIND on $NODE."
case $KIND in
    reboot) line=$(fault_reboot "$NODE") ;;
    cut) line=$(fault_cut "$NODE" "$CUT_S" $KEEP_SSH) ;;
    vmm) line=$(fault_vmm "$(unit .machine)") ;;
esac
within "$E2E_WAIT_S" "protection with a term above $term" \
    unit_is ".state == \"FAILED\" or (.state == \"PROTECTED\" and .term > $term)"
not_failed
took=$(($(now_us) - $(jq '.to_us - 500000' <<<"$line")))
echo "Protected again $(awk -v us="$took" 'BEGIN { printf "%.1f", us / 1e6 }') s after the failure:\
 worker $(unit .worker), term $(unit .term)."
[[ $KIND != cut ]] || echo "$NODE gets its network back ${CUT_S} s after the cut."
