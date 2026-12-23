def number(value):
    return f"{int(value):,}" if value == int(value) else f"{value:,g}"


def percent(share):
    return f"{number(round(100 * share, 10))}%"


def amount(value, unit):
    return f"{number(value)} {unit}{'' if value == 1 else 's'}"


def ordinal(n):
    ending = "th" if 10 <= n % 100 <= 20 else {1: "st", 2: "nd", 3: "rd"}.get(n % 10, "th")
    return f"{n}{ending}"
