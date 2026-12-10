package main

import (
	"bufio"
	"fmt"
	"os"
	"os/exec"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"time"
)

// memory of a process, in KiB. anon is the private, anonymous part (heap,
// stacks): what the process allocated itself, without the pages of its
// binary and shared libraries. It is only known on Linux; elsewhere it is
// the RSS.
type memory struct {
	rss  int64
	anon int64
}

func readMemory(pid int) (memory, error) {
	if runtime.GOOS == "linux" {
		return procStatus(pid)
	}
	out, err := exec.Command("ps", "-o", "rss=", "-p", strconv.Itoa(pid)).Output()
	if err != nil {
		return memory{}, err
	}
	rss, err := strconv.ParseInt(strings.TrimSpace(string(out)), 10, 64)
	return memory{rss: rss, anon: rss}, err
}

func procStatus(pid int) (memory, error) {
	f, err := os.Open(fmt.Sprintf("/proc/%d/status", pid))
	if err != nil {
		return memory{}, err
	}
	defer f.Close()
	var m memory
	s := bufio.NewScanner(f)
	for s.Scan() {
		fields := strings.Fields(s.Text())
		if len(fields) < 2 {
			continue
		}
		v, _ := strconv.ParseInt(fields[1], 10, 64)
		switch fields[0] {
		case "VmRSS:":
			m.rss = v
		case "RssAnon:":
			m.anon = v
		}
	}
	return m, s.Err()
}

// threads counts the threads of a process (Linux only; 0 elsewhere)
func threads(pid int) int {
	entries, err := os.ReadDir(fmt.Sprintf("/proc/%d/task", pid))
	if err != nil {
		return 0
	}
	return len(entries)
}

// peakSampler records the highest RSS of a process while a load runs
type peakSampler struct {
	stop chan struct{}
	done sync.WaitGroup
	peak int64
}

func samplePeak(pid int) *peakSampler {
	p := &peakSampler{stop: make(chan struct{})}
	p.done.Add(1)
	go func() {
		defer p.done.Done()
		t := time.NewTicker(50 * time.Millisecond)
		defer t.Stop()
		for {
			if m, err := readMemory(pid); err == nil && m.rss > p.peak {
				p.peak = m.rss
			}
			select {
			case <-p.stop:
				return
			case <-t.C:
			}
		}
	}()
	return p
}

func (p *peakSampler) finish() int64 {
	close(p.stop)
	p.done.Wait()
	return p.peak
}

// cpuTime is the CPU time (user and system) a process has used
func cpuTime(pid int) (time.Duration, error) {
	if runtime.GOOS == "linux" {
		b, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
		if err != nil {
			return 0, err
		}
		// Fields after the command name, which is in parentheses
		s := string(b)
		fields := strings.Fields(s[strings.LastIndexByte(s, ')')+1:])
		if len(fields) < 13 {
			return 0, fmt.Errorf("unexpected /proc/%d/stat", pid)
		}
		utime, _ := strconv.ParseInt(fields[11], 10, 64)
		stime, _ := strconv.ParseInt(fields[12], 10, 64)
		// Clock ticks of 10 ms (USER_HZ is 100 on every Linux architecture)
		return time.Duration(utime+stime) * 10 * time.Millisecond, nil
	}
	out, err := exec.Command("ps", "-o", "time=", "-p", strconv.Itoa(pid)).Output()
	if err != nil {
		return 0, err
	}
	return parseCPUTime(strings.TrimSpace(string(out)))
}

// parseCPUTime parses ps's [[dd-]hh:]mm:ss.ss
func parseCPUTime(s string) (time.Duration, error) {
	var total float64
	days, rest, ok := strings.Cut(s, "-")
	if !ok {
		days, rest = "0", s
	}
	d, err := strconv.ParseFloat(days, 64)
	if err != nil {
		return 0, err
	}
	for _, part := range strings.Split(rest, ":") {
		v, err := strconv.ParseFloat(part, 64)
		if err != nil {
			return 0, err
		}
		total = total*60 + v
	}
	return time.Duration((d*86400 + total) * float64(time.Second)), nil
}
