-- GitHub, two ways in.  A tool marked public never carries a token, even
-- when the vault has one: that's all a researcher gets.  The rest act as
-- the user, once they've asked for something of theirs and signed in.
return {
  name = "github",
  description = "GitHub: public code signed out, the user's own account signed in",
  hosts = {"api.github.com", "raw.githubusercontent.com"},
  base_url = "https://api.github.com",
  auth = {
    page = "https://github.com/settings/personal-access-tokens/new",
    asks = "token",
    why = "A GitHub token, because you asked for something from your GitHub account. Read-only is enough to look things up.",
    check = "me",
  },
  operations = {
    me = {path = "/user", hidden = true},
    search_repositories = {
      path = "/search/repositories",
      query = {"q", "per_page"},
      description = "Search public repositories; q takes GitHub's qualifiers",
    },
    code_search = {
      path = "/search/code",
      query = {"q", "per_page"},
      headers = {Accept = "application/vnd.github.text-match+json"},
      description = "Search code across repositories, with the matching lines",
    },
    get_tree = {
      path = "/repos/{owner}/{repo}/git/trees/{ref}",
      query = {"recursive"},
      description = "Every file and folder of a repository at a ref",
    },
  },
  tools = {
    find_repos = {
      public = true,
      description = "Search public GitHub repositories, signed out: a site's SDKs, unofficial clients and API descriptions.",
      input = {
        type = "object",
        properties = {
          query = {
            type = "string",
            description = "Words, plus GitHub's qualifiers such as language:python or in:readme",
          },
          limit = {type = "integer", description = "How many, 10 if not given"},
        },
        required = {"query"},
      },
    },
    find_files = {
      public = true,
      description = "List a public GitHub repository's files, signed out, to pick which to read.",
      input = {
        type = "object",
        properties = {
          repo = {type = "string", description = "owner/name"},
          match = {type = "string", description = "Only paths containing this, such as openapi or .py"},
          ref = {type = "string", description = "A branch, tag or commit; the default branch if not given"},
        },
        required = {"repo"},
      },
    },
    find_in_files = {
      public = true,
      description = "Search the code of one public GitHub repository for some text, signed out: an API host, a path, a login. Shows matching lines.",
      input = {
        type = "object",
        properties = {
          repo = {type = "string", description = "owner/name"},
          text = {type = "string", description = "Plain text, any case"},
          match = {type = "string", description = "Only files whose path contains this"},
          ref = {type = "string", description = "A branch, tag or commit; the default branch if not given"},
        },
        required = {"repo", "text"},
      },
    },
    read_file = {
      public = true,
      description = "Read a file of a public GitHub repository, signed out.",
      input = {
        type = "object",
        properties = {
          repo = {type = "string", description = "owner/name"},
          path = {type = "string"},
          ref = {type = "string", description = "A branch, tag or commit; the default branch if not given"},
          from = {type = "integer", description = "Byte to start at, for the rest of a long file"},
        },
        required = {"repo", "path"},
      },
    },
    search_code = {
      description = "Search code across GitHub as the user. Needs sign_in, so only when the user asked for something from their GitHub account.",
      input = {
        type = "object",
        properties = {query = {type = "string", description = "GitHub code search syntax"}},
        required = {"query"},
      },
    },
    get = {
      description = "Read anything from the user's GitHub account through its REST API: their repositories (/user/repos), pull requests (/search/issues?q=is:pr+author:@me), notifications (/notifications). Needs sign_in, so only when the user asked for something from their account.",
      input = {
        type = "object",
        properties = {
          path = {type = "string", description = "From api.github.com, with its query, such as /user/repos?sort=pushed"},
        },
        required = {"path"},
      },
    },
  },
}
