package extend

import (
	"context"
	"regexp"
	"sort"
	"strings"
	"time"
	"unicode/utf8"
)

type matchBudget struct {
	ctx   context.Context
	cells int
}

func (b *matchBudget) check() *ToolError {
	if b.ctx.Err() != nil {
		return failure("MATCH_RESOURCE_LIMIT", "Replacement matching exceeded its deadline.")
	}
	return nil
}

func literalSpans(ctx context.Context, text, search string) ([]textSpan, *ToolError) {
	var spans []textSpan
	for offset := 0; offset <= len(text)-len(search); {
		if ctx.Err() != nil {
			return nil, failure("MATCH_RESOURCE_LIMIT", "Replacement matching exceeded its deadline.")
		}
		index := strings.Index(text[offset:], search)
		if index < 0 {
			break
		}
		index += offset
		spans = append(spans, textSpan{index, index + len(search)})
		if len(spans) > 10_000 {
			return nil, failure("MATCH_RESOURCE_LIMIT", "Replacement exceeds 10000 candidates.")
		}
		_, size := utf8.DecodeRuneInString(text[index:])
		offset = index + size
	}
	return spans, nil
}

func chooseSpans(ctx context.Context, text, old string, spans []textSpan, replaceAll bool) ([]textSpan, *ToolError) {
	sort.Slice(spans, func(i, j int) bool {
		if spans[i].start == spans[j].start {
			return spans[i].end < spans[j].end
		}
		return spans[i].start < spans[j].start
	})
	unique := spans[:0]
	for _, span := range spans {
		if span.end <= span.start {
			continue
		}
		if len(unique) == 0 || unique[len(unique)-1] != span {
			unique = append(unique, span)
		}
	}
	if len(unique) == 0 {
		return nil, nil
	}
	chosen := text[unique[0].start:unique[0].end]
	oldLines := strings.Count(old, "\n") + 1
	for _, span := range unique {
		matched := text[span.start:span.end]
		if strings.Count(matched, "\n")+1 >= max(oldLines+3, oldLines*2) ||
			oldLines > 1 && utf8.RuneCountInString(strings.TrimSpace(matched)) >
				max(utf8.RuneCountInString(strings.TrimSpace(old))+500, utf8.RuneCountInString(strings.TrimSpace(old))*4) {
			return nil, failure("MATCH_SPAN_TOO_LARGE", "Matched span is disproportionate to oldString.")
		}
		if replaceAll && matched != chosen {
			return nil, failure("AMBIGUOUS_MATCH", "Multiple different tolerant candidates match; provide exact context.")
		}
	}
	if !replaceAll {
		if len(unique) != 1 {
			return nil, failure("AMBIGUOUS_MATCH", "Multiple positions match oldString; provide more context or explicit replaceAll.")
		}
		return unique, nil
	}
	all, failed := literalSpans(ctx, text, chosen)
	if failed != nil {
		return nil, failed
	}
	result := all[:0]
	end := -1
	for _, span := range all {
		if span.start >= end {
			result = append(result, span)
			end = span.end
		}
	}
	return result, nil
}

type matchLine struct {
	text       string
	start, end int
}

func matchLines(text string) []matchLine {
	var result []matchLine
	for offset := 0; offset < len(text); {
		end := strings.IndexByte(text[offset:], '\n')
		if end < 0 {
			result = append(result, matchLine{text[offset:], offset, len(text)})
			break
		}
		end += offset
		result = append(result, matchLine{text[offset:end], offset, end})
		offset = end + 1
	}
	return result
}

func spanOfLines(text string, lines []matchLine, start, count int, trailingNewline bool) textSpan {
	end := lines[start+count-1].end
	if trailingNewline && end < len(text) && text[end] == '\n' {
		end++
	}
	return textSpan{lines[start].start, end}
}

func findReplacement(ctx context.Context, text, old, mode string, replaceAll bool) ([]textSpan, string, *ToolError) {
	deadline, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	exact, failed := literalSpans(deadline, text, old)
	if failed != nil {
		return nil, "", failed
	}
	if len(exact) != 0 {
		selected, failed := chooseSpans(deadline, text, old, exact, replaceAll)
		return selected, "exact", failed
	}
	if mode == "exact" {
		return nil, "", failure("TEXT_NOT_FOUND", "oldString does not occur in the file.")
	}
	if strings.TrimSpace(old) == "" {
		return nil, "", failure("INVALID_ARGUMENTS", "safe matching requires non-whitespace oldString.")
	}
	if strings.Count(text, "\n") > 100_000 {
		return nil, "", failure("MATCH_RESOURCE_LIMIT", "Safe matching exceeds 100000 source lines.")
	}
	budget := &matchBudget{ctx: deadline}
	lines, wanted := matchLines(text), matchLines(old)
	trailing := strings.HasSuffix(old, "\n")
	if len(wanted) == 0 {
		return nil, "", failure("TEXT_NOT_FOUND", "oldString does not contain a matchable block.")
	}
	type strategy struct {
		name string
		run  func() ([]textSpan, *ToolError)
	}
	windows := func(compare func([]matchLine) bool) ([]textSpan, *ToolError) {
		var spans []textSpan
		for i := 0; i+len(wanted) <= len(lines); i++ {
			if failed := budget.check(); failed != nil {
				return nil, failed
			}
			block := lines[i : i+len(wanted)]
			if compare(block) {
				spans = append(spans, spanOfLines(text, lines, i, len(wanted), trailing))
				if len(spans) > 10_000 {
					return nil, failure("MATCH_RESOURCE_LIMIT", "More than 10000 tolerant candidates.")
				}
			}
		}
		return spans, nil
	}
	strategies := []strategy{
		{"lineTrimmed", func() ([]textSpan, *ToolError) {
			return windows(func(block []matchLine) bool {
				for i := range wanted {
					if strings.TrimSpace(block[i].text) != strings.TrimSpace(wanted[i].text) {
						return false
					}
				}
				return true
			})
		}},
		{"blockAnchor", func() ([]textSpan, *ToolError) {
			if len(wanted) < 3 {
				return nil, nil
			}
			var spans []textSpan
			delta := max(1, len(wanted)/4)
			for i := 0; i < len(lines); i++ {
				if failed := budget.check(); failed != nil {
					return nil, failed
				}
				if strings.TrimSpace(lines[i].text) != strings.TrimSpace(wanted[0].text) {
					continue
				}
				for count := max(3, len(wanted)-delta); count <= len(wanted)+delta && i+count <= len(lines); count++ {
					if strings.TrimSpace(lines[i+count-1].text) != strings.TrimSpace(wanted[len(wanted)-1].text) {
						continue
					}
					similarity := 0.0
					middle := min(count, len(wanted)) - 2
					for j := 1; j <= middle; j++ {
						value, failed := lineSimilarity(budget, strings.TrimSpace(lines[i+j].text), strings.TrimSpace(wanted[j].text))
						if failed != nil {
							return nil, failed
						}
						similarity += value / float64(middle)
					}
					if similarity >= 0.65 {
						spans = append(spans, spanOfLines(text, lines, i, count, trailing))
					}
					if len(spans) > 10_000 {
						return nil, failure("MATCH_RESOURCE_LIMIT", "More than 10000 anchor candidates.")
					}
				}
			}
			return spans, nil
		}},
		{"whitespaceNormalized", func() ([]textSpan, *ToolError) {
			parts := strings.Split(old, "\n")
			for i, line := range parts {
				words := strings.Fields(line)
				for j := range words {
					words[j] = regexp.QuoteMeta(words[j])
				}
				parts[i] = strings.Join(words, `[\t\p{Zs}]+`)
			}
			pattern, err := regexp.Compile(strings.Join(parts, `[\t\p{Zs}]*\n[\t\p{Zs}]*`))
			if err != nil {
				return nil, failure("MATCH_RESOURCE_LIMIT", "Whitespace matching pattern is too complex: "+err.Error())
			}
			if failed := budget.check(); failed != nil {
				return nil, failed
			}
			var spans []textSpan
			for offset := 0; offset < len(text); {
				if failed := budget.check(); failed != nil {
					return nil, failed
				}
				index := pattern.FindStringIndex(text[offset:])
				if index == nil {
					break
				}
				start, end := offset+index[0], offset+index[1]
				spans = append(spans, textSpan{start, end})
				if len(spans) > 10_000 {
					return nil, failure("MATCH_RESOURCE_LIMIT", "More than 10000 whitespace candidates.")
				}
				_, size := utf8.DecodeRuneInString(text[start:])
				offset = start + size
			}
			return spans, nil
		}},
		{"indentationFlexible", func() ([]textSpan, *ToolError) {
			want := withoutIndent(wanted)
			return windows(func(block []matchLine) bool { return withoutIndent(block) == want })
		}},
		{"escapeNormalized", func() ([]textSpan, *ToolError) {
			unescaped := unescapeLiteral(old)
			spans, failed := literalSpans(deadline, text, unescaped)
			if failed != nil {
				return nil, failed
			}
			more, failed := windows(func(block []matchLine) bool {
				var parts []string
				for _, line := range block {
					parts = append(parts, line.text)
				}
				actual := strings.Join(parts, "\n")
				if trailing {
					actual += "\n"
				}
				return unescapeLiteral(actual) == unescaped
			})
			return append(spans, more...), failed
		}},
		{"trimmedBoundary", func() ([]textSpan, *ToolError) {
			trimmed := strings.TrimSpace(old)
			if trimmed == old {
				return nil, nil
			}
			return literalSpans(deadline, text, trimmed)
		}},
		{"contextAware", func() ([]textSpan, *ToolError) {
			if len(wanted) < 3 {
				return nil, nil
			}
			return windows(func(block []matchLine) bool {
				if strings.TrimSpace(block[0].text) != strings.TrimSpace(wanted[0].text) ||
					strings.TrimSpace(block[len(block)-1].text) != strings.TrimSpace(wanted[len(wanted)-1].text) {
					return false
				}
				total, equal := 0, 0
				for i := 1; i < len(wanted)-1; i++ {
					a, b := strings.TrimSpace(block[i].text), strings.TrimSpace(wanted[i].text)
					if a != "" || b != "" {
						total++
						if a == b {
							equal++
						}
					}
				}
				return total == 0 || float64(equal)/float64(total) >= 0.5
			})
		}},
	}
	for _, strategy := range strategies {
		spans, failed := strategy.run()
		if failed != nil {
			return nil, "", failed
		}
		if failed := budget.check(); failed != nil {
			return nil, "", failed
		}
		selected, failed := chooseSpans(deadline, text, old, spans, replaceAll)
		if failed != nil {
			return nil, "", failed
		}
		if len(selected) != 0 {
			return selected, strategy.name, nil
		}
	}
	return nil, "", failure("TEXT_NOT_FOUND", "No unambiguous exact or safe match for oldString.")
}

func withoutIndent(lines []matchLine) string {
	minimum := -1
	for _, line := range lines {
		if strings.TrimSpace(line.text) == "" {
			continue
		}
		count := len(line.text) - len(strings.TrimLeft(line.text, " \t"))
		if minimum < 0 || count < minimum {
			minimum = count
		}
	}
	var result strings.Builder
	for i, line := range lines {
		if i != 0 {
			result.WriteByte('\n')
		}
		value := line.text
		if minimum > 0 && strings.TrimSpace(value) != "" {
			value = value[minimum:]
		}
		result.WriteString(value)
	}
	return result.String()
}

func unescapeLiteral(text string) string {
	replacer := strings.NewReplacer(
		`\\`, `\`, `\n`, "\n", `\t`, "\t", `\r`, "\r",
		`\'`, "'", `\"`, `"`, "\\`", "`", `\$`, "$",
	)
	return replacer.Replace(text)
}

func lineSimilarity(budget *matchBudget, a, b string) (float64, *ToolError) {
	leftSize, rightSize := utf8.RuneCountInString(a), utf8.RuneCountInString(b)
	if leftSize == 0 && rightSize == 0 {
		return 1, nil
	}
	if leftSize == 0 || rightSize == 0 {
		return 0, nil
	}
	cost := int64(leftSize) * int64(rightSize)
	if cost > 1_000_000-int64(budget.cells) {
		return 0, failure("MATCH_RESOURCE_LIMIT", "Edit-distance matching exceeds 1000000 cells.")
	}
	budget.cells += int(cost)
	left, right := []rune(a), []rune(b)
	previous := make([]int, len(right)+1)
	for i := range previous {
		previous[i] = i
	}
	current := make([]int, len(previous))
	for i, x := range left {
		if failed := budget.check(); failed != nil {
			return 0, failed
		}
		current[0] = i + 1
		for j, y := range right {
			substitution := 0
			if x != y {
				substitution = 1
			}
			current[j+1] = min(current[j]+1, previous[j+1]+1, previous[j]+substitution)
		}
		previous, current = current, previous
	}
	return 1 - float64(previous[len(right)])/float64(max(len(left), len(right))), nil
}
