# Печатает остановки машины, в мс. Аргумент — как часто смотреть на часы, тоже в мс; короче трёх таких шагов остановки не
# видны. Монотонные часы гостя идут и пока машину держит Capture, а обычные virtax при этом переставляет. В образе Redis
# есть только perl-base, без Time::HiRes, поэтому время спрашиваем у ядра: 228 — clock_gettime на x86-64, 1 —
# CLOCK_MONOTONIC. Без одинарных кавычек: файл целиком уходит в perl -e.
$| = 1;
my $step = shift;
sub now {
    my $time = pack "q2", 0, 0;
    syscall(228, 1, $time) == 0 or die "clock_gettime: $!";
    my ($s, $ns) = unpack "q2", $time;
    return $s * 1e3 + $ns / 1e6;
}
for (my $was = now(); ; ) {
    select undef, undef, undef, $step / 1000;
    my $at = now();
    printf "%.1f\n", $at - $was if $at - $was > 3 * $step;
    $was = $at;
}
