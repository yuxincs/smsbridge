PRETTIER := prettier --ignore-path .gitignore

.PHONY: fmt-check fmt

fmt-check:
	cargo fmt --all --check
	$(PRETTIER) --check .

fmt:
	cargo fmt --all
	$(PRETTIER) --write .
