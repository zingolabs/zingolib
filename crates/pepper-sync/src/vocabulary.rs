#![forbid(unsafe_code)]

use zl_common::blockchain;
use zl_netutils::wire;

use crate::protocol;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zcash;

impl wire::Vocabulary for Zcash {
    type TreeState = blockchain::TreeStateReply;

    fn tree_state(reply: protocol::TreeState) -> Self::TreeState {
        blockchain::TreeStateReply {
            height: blockchain::TreeStateReply::block_height(reply.height),
            hash: blockchain::TreeStateReply::block_hash(&reply.hash),
            sapling_tree: blockchain::Tree::from_hex(&reply.sapling_tree),
            orchard_tree: blockchain::Tree::from_hex(&reply.orchard_tree),
            ironwood_tree: blockchain::Tree::from_hex(&reply.ironwood_tree),
        }
    }
}
