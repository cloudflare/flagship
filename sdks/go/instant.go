package flagship

import (
	"regexp"
	"strconv"
	"strings"
	"time"
)

var (
	instantPattern    = regexp.MustCompile(`^([+-][0-9]{6}|[0-9]{4})(-?)([0-9]{2})(-?)([0-9]{2})[Tt ]([0-9:.,]+)([Zz]|[+-][0-9:.,]+)`)
	instantClock      = regexp.MustCompile(`^([0-9]{2})(?:(:?)([0-9]{2})(?:(:?)([0-9]{2})(?:[.,]([0-9]{1,9}))?)?)?$`)
	instantZone       = regexp.MustCompile(`^\[!?(?:[+-](?:[01][0-9]|2[0-3])(?::?[0-5][0-9])?|[A-Za-z._][A-Za-z0-9._+-]*(?:/[A-Za-z0-9._+-]+)*)\]`)
	instantAnnotation = regexp.MustCompile(`^\[(!?)([a-z_][a-z0-9_-]*)=[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*\]`)
)

func validInstantAnnotations(suffix string) bool {
	suffix = suffix[len(instantZone.FindString(suffix)):]
	calendarSeen, calendarCritical := false, false
	for suffix != "" {
		match := instantAnnotation.FindStringSubmatch(suffix)
		if match == nil {
			return false
		}
		critical := match[1] == "!"
		if match[2] == "u-ca" {
			if calendarSeen && (critical || calendarCritical) {
				return false
			}
			calendarSeen, calendarCritical = true, critical
		} else if critical {
			return false
		}
		suffix = suffix[len(match[0]):]
	}
	return true
}

func instantNumber(digits string) int {
	number, _ := strconv.Atoi(digits)
	return number
}

func parseInstantClock(value string, maxSecond int) (time.Duration, bool) {
	match := instantClock.FindStringSubmatch(value)
	if match == nil || (match[5] != "" && match[2] != match[4]) {
		return 0, false
	}
	hour, minute, second := instantNumber(match[1]), instantNumber(match[3]), instantNumber(match[5])
	if hour > 23 || minute > 59 || second > maxSecond {
		return 0, false
	}
	fraction := match[6]
	nanos := instantNumber(fraction + strings.Repeat("0", 9-len(fraction)))
	seconds := hour*3600 + minute*60 + min(second, 59)
	return time.Duration(seconds)*time.Second + time.Duration(nanos), true
}

func parseInstantMillis(value any) (int64, bool) {
	text, ok := value.(string)
	if !ok {
		return 0, false
	}
	match := instantPattern.FindStringSubmatch(text)
	if match == nil || match[1] == "-000000" || match[2] != match[4] || !validInstantAnnotations(text[len(match[0]):]) {
		return 0, false
	}
	year, month, day := instantNumber(match[1]), time.Month(instantNumber(match[3])), instantNumber(match[5])
	date := time.Date(year, month, day, 0, 0, 0, 0, time.UTC)
	if actualYear, actualMonth, actualDay := date.Date(); actualYear != year || actualMonth != month || actualDay != day {
		return 0, false
	}

	clock, ok := parseInstantClock(match[6], 60)
	if !ok {
		return 0, false
	}
	zone := match[7]
	if len(zone) > 1 {
		offset, ok := parseInstantClock(zone[1:], 59)
		if !ok {
			return 0, false
		}
		if zone[0] == '-' {
			offset = -offset
		}
		clock -= offset
	}
	instant := date.Add(clock)
	const maxEpochMillis = 8_640_000_000_000_000
	millis := instant.UnixMilli()
	if millis < -maxEpochMillis || millis > maxEpochMillis ||
		(millis == maxEpochMillis && instant.Nanosecond()%1_000_000 != 0) {
		return 0, false
	}
	return millis, true
}
