ZIG ?= zig
OUT_DIR ?= ../../dist
LIB := $(OUT_DIR)/libmu5250_ipacm_shim.so

.PHONY: all clean
all: $(LIB)

$(LIB): shim.c Makefile
	mkdir -p "$(OUT_DIR)"
	$(ZIG) cc -target aarch64-linux-musl -shared -fPIC -Oz -Wall -Wextra -Werror -Wl,-soname,$(@F) -o "$@" "$<"

clean:
	rm -f "$(LIB)"
