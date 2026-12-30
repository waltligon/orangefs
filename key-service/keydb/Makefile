# Build the dbpf helper against an already-configured OrangeFS tree.
#   make -C key-service/keydb OFS=../.. BACKEND=lmdb
OFS ?= ../..
BACKEND ?= lmdb
INC = -I$(OFS) -I$(OFS)/include -I$(OFS)/src/io/trove -I$(OFS)/src/io/trove/trove-dbpf \
	-I$(OFS)/src/common/misc -I$(OFS)/src/common/gossip -I$(OFS)/src/common/gen-locks \
	-I$(OFS)/src/common/quicklist -I$(OFS)/src/common/quickhash -I$(OFS)/src/common/id-generator \
	-I$(OFS)/src/io/bmi -I$(OFS)/src/io/buffer -I$(OFS)/src/io/description \
	-I$(OFS)/src/common/security -I$(OFS)/src/proto -I$(OFS)/src/common/lmdb -I$(OFS)/src/server \
	-D_GNU_SOURCE -D_FILE_OFFSET_BITS=64

ifeq ($(BACKEND),bdb)
DBSRC = $(OFS)/src/io/trove/trove-dbpf/dbpf-db-bdb.c
LIBS = -ldb
else
DBSRC = $(OFS)/src/io/trove/trove-dbpf/dbpf-db-lmdb.c
LIBS = -llmdb
endif

pvfs2-keydb: pvfs2-keydb.c $(DBSRC)
	$(CC) -O2 $(INC) pvfs2-keydb.c $(DBSRC) $(LIBS) -lpthread -o $@

clean:
	rm -f pvfs2-keydb
